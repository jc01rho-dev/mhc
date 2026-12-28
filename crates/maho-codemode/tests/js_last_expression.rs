//! The block and `using` cases of senpi kernel-js-last-expression.test.ts (senpi#7381).
use maho_codemode::kernels::{
    js::context_manager::JavaScriptKernel, shared::subprocess_contract::KernelRunInput,
};
use serde_json::Value;
use std::path::Path;

async fn values(session: &str, cells: &[&str]) -> Vec<Option<Value>> {
    value_reprs(session, cells)
        .await
        .into_iter()
        .map(|repr| repr.map(|text| serde_json::from_str(&text).expect("JSON value")))
        .collect()
}

async fn value_reprs(session: &str, cells: &[&str]) -> Vec<Option<String>> {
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
        values.push(result["valueRepr"].as_str().map(str::to_owned));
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

#[tokio::test]
async fn operators_continue_objects_but_can_start_expressions_after_blocks() {
    let results = values(
        "object-operators",
        &[
            "{ a: 1 } + 2",
            "{ a: 1 } + 2; /* result */",
            "{ a: 1 } + 2; // result",
            "{ a: 1, b: 2 } instanceof Object",
            "{ valueOf() { return 12; } } / 3",
            "{ valueOf() { return 12; } } / 3; // result",
            "{ valueOf() { return 12; } } / 3; /* result */",
            "{ valueOf() { return 12; } }\n/ 3; // result",
            "{ valueOf() { return 12; } } / 3; // 4; {}",
            "{ a: 1 } !== null",
            "{ using x = null; } -2",
            "if (true) {} +3",
            "{} /ok/.test('ok')",
        ],
    )
    .await;
    assert_eq!(
        results,
        [
            Some(serde_json::json!("[object Object]2")),
            Some(serde_json::json!("[object Object]2")),
            Some(serde_json::json!("[object Object]2")),
            Some(serde_json::json!(true)),
            Some(serde_json::json!(4)),
            Some(serde_json::json!(4)),
            Some(serde_json::json!(4)),
            Some(serde_json::json!(4)),
            Some(serde_json::json!(4)),
            Some(serde_json::json!(true)),
            Some(serde_json::json!(-2)),
            Some(serde_json::json!(3)),
            Some(serde_json::json!(true)),
        ]
    );
}

#[tokio::test]
async fn only_cell_returns_bypass_the_auto_display_limit() {
    let results = value_reprs(
        "block-returns",
        &[
            r#"if (true) { return "x".repeat(10000); } 0"#,
            r#"try { if (true) { return "x".repeat(10000); } } finally {} 0"#,
            r#"function f() { if (true) { return "x".repeat(10000); } } f()"#,
            "if (true) { const f = () => { return 1; }; } 42",
            "{ return() { return 42; } }.return()",
            r#"if (true) { for await (const x of [1]) { return "x".repeat(10000); } } 0"#,
            r#"if (true) {
  print("before")
  {
    return "x".repeat(10000);
  }
} 0"#,
            r#"if (true) {
  print("before") /*
  */ {
    return "x".repeat(10000);
  }
} 0"#,
            r#"outer: { return "x".repeat(10000); }; 0"#,
        ],
    )
    .await;
    let full = serde_json::to_string(&"x".repeat(10_000)).expect("JSON string");
    assert_eq!(results[0].as_deref(), Some(full.as_str()));
    assert_eq!(results[1].as_deref(), Some(full.as_str()));
    let capped = results[2].as_deref().expect("auto-displayed call");
    assert_eq!(capped.len(), 8_192);
    assert!(capped.starts_with(&full[..8_000]));
    assert_eq!(results[3].as_deref(), Some("42"));
    assert_eq!(results[4].as_deref(), Some("42"));
    assert_eq!(results[5].as_deref(), Some(full.as_str()));
    assert_eq!(results[6].as_deref(), Some(full.as_str()));
    assert_eq!(results[7].as_deref(), Some(full.as_str()));
    assert_eq!(results[8].as_deref(), Some(full.as_str()));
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
