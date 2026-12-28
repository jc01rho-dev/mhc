//! senpi js-kernel-typescript-cells.test.ts (senpi#7381): `jsCells.typescript` runs TypeScript cells with their types
//! erased in place. The diagnostic case lives in eval_js_parse_diagnostic.rs.
use maho_ai::utils::abort::AbortController;
use maho_codemode::{
    bridge::protocol::{BridgeConnectionConfig, KernelMemoryThresholds},
    config::feature_settings::JsCellsSettings,
    kernels::{
        js::{
            context_manager::{JavaScriptKernel, JavaScriptKernelStart},
            erase_types::{TypeErasure, erase_typescript},
            local_module_loader::{
                LocalModuleLoader, LocalModuleLoaderOptions, PREPARED_CELL_PREFIX,
            },
        },
        shared::subprocess_contract::KernelRunInput,
    },
};
use serde_json::Value;
use std::{path::Path, sync::Arc, time::Duration};

pub(crate) async fn kernel_with(session: &str, js_cells: JsCellsSettings) -> JavaScriptKernel {
    tokio::time::timeout(
        Duration::from_secs(10),
        JavaScriptKernel::start_with_memory(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            session,
            JavaScriptKernelStart {
                isolation: Default::default(),
                parallel_pool_width: 2,
                session_env: None,
                connection: BridgeConnectionConfig {
                    port: 1,
                    token: "js-cells-test".into(),
                    local_roots: None,
                    artifacts_dir: None,
                    parallel_pool_width: Some(2),
                },
                names: Arc::new(|| Ok((vec![], vec![]))),
                shutdown: AbortController::new(),
                memory: KernelMemoryThresholds {
                    gc_watermark_bytes: 1_073_741_824,
                    notice_bytes: 1_610_612_736,
                    ceiling_bytes: 2_147_483_648,
                },
                env_passthrough: None,
                js_cells,
            },
        ),
    )
    .await
    .expect("bounded start")
    .expect("kernel")
}

async fn typescript_kernel(session: &str) -> JavaScriptKernel {
    let js_cells = JsCellsSettings {
        typescript: true,
        ..Default::default()
    };
    kernel_with(session, js_cells).await
}

async fn cell(kernel: &JavaScriptKernel, id: &str, code: &str) -> Value {
    let input = KernelRunInput {
        cell_id: id.into(),
        code: code.into(),
        timeout_ms: Some(10_000),
    };
    kernel.run(input, |_| {}).await.expect("cell result")
}

#[tokio::test]
async fn runs_a_typescript_cell_and_keeps_its_bindings_for_later_cells() {
    let kernel = typescript_kernel("ts-cell").await;
    let first = cell(
        &kernel,
        "first",
        &[
            "type Row = { id: number; label?: string };",
            "interface Named { readonly name: string }",
            "const rows: Row[] = [{ id: 1 }, { id: 2 }] satisfies Row[];",
            "function total<T extends Row>(items: readonly T[]): number { return items.reduce((sum, row) => sum + row.id, 0); }",
            "class Box<T> implements Named { public readonly name: string = 'box'; private value?: T; }",
            "total(rows) + new Box<number>().name.length",
        ]
        .join("\n"),
    )
    .await;
    let later = cell(
        &kernel,
        "later",
        "rows.map((row: { id: number }) => row.id * 10)",
    )
    .await;
    kernel.close().await.expect("close");
    assert_eq!(first["valueRepr"], "6", "{first}");
    assert_eq!(later["valueRepr"], "[10,20]", "{later}");
}

#[tokio::test]
async fn never_reinterprets_valid_javascript_as_typescript() {
    let kernel = typescript_kernel("ts-comparison").await;
    let run = cell(
        &kernel,
        "comparison",
        "const a = 1, b = 2, c = 3;\na < b > (c)",
    )
    .await;
    kernel.close().await.expect("close");
    assert_eq!(run["valueRepr"], "false", "{run}");
}

#[tokio::test]
async fn type_imports_never_load_modules_or_create_value_bindings() {
    let kernel = typescript_kernel("ts-imports").await;
    for (id, code) in [
        ("whole", "import type { T } from './missing'; 42"),
        ("named", "import { type X } from './missing'; 42"),
        (
            "first",
            "import { type Stats /* first */, statSync } from 'node:fs'; return typeof Stats === 'undefined' && typeof statSync === 'function' ? 42 : 0;",
        ),
        (
            "middle",
            "import { readFile, type Dirent // middle\n, readdir } from 'node:fs'; return typeof Dirent === 'undefined' && typeof readFile === 'function' && typeof readdir === 'function' ? 42 : 0;",
        ),
        (
            "last",
            "import { createReadStream, type ReadStream /* last */ } from 'node:fs'; return typeof ReadStream === 'undefined' && typeof createReadStream === 'function' ? 42 : 0;",
        ),
        (
            "mixed",
            "import { type Stats, existsSync } from 'node:fs'; return typeof Stats === 'undefined' && typeof existsSync === 'function' ? 42 : 0;",
        ),
    ] {
        let result = cell(&kernel, id, code).await;
        assert_eq!(result["valueRepr"], "42", "{id}: {result}");
    }
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn multiline_assertions_keep_the_returned_and_thrown_values() {
    let kernel = typescript_kernel("ts-assertion-asi").await;
    for (id, code) in [
        (
            "returned",
            "function f() { return <number>\n  42; } return f();",
        ),
        (
            "thrown",
            "try { throw<number>\n  40 + 2; } catch (e) { return e; }",
        ),
    ] {
        let result = cell(&kernel, id, code).await;
        assert_eq!(result["valueRepr"], "42", "{id}: {result}");
    }
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn comments_after_types_do_not_join_calls_or_indexes_to_the_previous_statement() {
    let kernel = typescript_kernel("ts-comment-asi").await;
    for (id, code) in [
        (
            "call",
            "let n = 0; const x = 1 as number // typed\n(() => { n = 41; })(); return x + n;",
        ),
        (
            "array",
            "let sum = 0; const y = 1 satisfies number /* typed\n */ [20, 21].forEach(v => sum += v); return y + sum;",
        ),
    ] {
        let result = cell(&kernel, id, code).await;
        assert_eq!(result["valueRepr"], "42", "{id}: {result}");
    }
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn a_commented_this_parameter_does_not_consume_a_runtime_argument() {
    let kernel = typescript_kernel("ts-comment-comma").await;
    let result = cell(
        &kernel,
        "receiver",
        "function f(this: Context /* receiver */, value: number) { return value; } return f(42);",
    )
    .await;
    kernel.close().await.expect("close");
    assert_eq!(result["valueRepr"], "42", "{result}");
}

#[tokio::test]
async fn type_only_exports_do_not_require_a_module_or_a_runtime_binding() {
    let kernel = typescript_kernel("ts-exports").await;
    for (id, code) in [
        ("local", "type T = number; export { type T };\n42"),
        (
            "reexport",
            "export { type A, /* alias */ type B as C } from './missing';\n42",
        ),
        (
            "default",
            "export default interface I { value: number }\n42",
        ),
    ] {
        let result = cell(&kernel, id, code).await;
        assert_eq!(result["valueRepr"], "42", "{id}: {result}");
    }
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn only_real_type_arguments_are_erased_before_a_template() {
    let kernel = typescript_kernel("ts-tag").await;
    let comparison = cell(
        &kernel,
        "compare",
        "const n: number = 1; return n < 1 + 2 > `0`;",
    )
    .await;
    let tag = cell(
        &kernel,
        "tag",
        "const tagFn = (): number => 42; return tagFn<A | B>`x`;",
    )
    .await;
    kernel.close().await.expect("close");
    assert_eq!(comparison["valueRepr"], "true", "{comparison}");
    assert_eq!(tag["valueRepr"], "42", "{tag}");
}

#[tokio::test]
async fn flow_annotations_are_rejected_before_side_effects() {
    let kernel = typescript_kernel("ts-flow").await;
    for (id, code) in [
        ("star", "const bad: * = 1; globalThis.ran = true;"),
        (
            "maybe",
            "type Bad = { field: ?number }; globalThis.ran = true;",
        ),
    ] {
        let result = cell(&kernel, id, code).await;
        assert_eq!(result["error"]["code"], "js_cell_parse_error", "{result}");
    }
    let later = cell(&kernel, "later", "globalThis.ran === undefined").await;
    kernel.close().await.expect("close");
    assert_eq!(later["valueRepr"], "true", "{later}");
}

#[tokio::test]
async fn refuses_typescript_that_generates_runtime_code() {
    let kernel = typescript_kernel("ts-enum").await;
    let run = cell(&kernel, "enum", "const ok = 1;\nenum Color { Red }").await;
    kernel.close().await.expect("close");
    assert_eq!(run["ok"], false);
    let message = run["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("TypeScript enum at line 2, column 1"),
        "{message}"
    );
}

#[tokio::test]
async fn typescript_stays_a_syntax_error_when_the_setting_is_off() {
    let kernel = kernel_with("ts-off", JsCellsSettings::default()).await;
    let run = cell(&kernel, "typed", "const typed: number = 1;\ntyped").await;
    kernel.close().await.expect("close");
    assert_eq!(run["ok"], false);
    assert_eq!(run["error"]["code"], "js_cell_parse_error");
}

#[test]
fn only_a_typescript_loader_sends_the_erased_source() {
    let payload = |typescript_cells: bool, code: &str| -> Value {
        let loader = LocalModuleLoader::new(&LocalModuleLoaderOptions {
            cwd: env!("CARGO_MANIFEST_DIR").into(),
            local_roots: None,
            artifacts_dir: None,
            typescript_cells,
        })
        .expect("loader");
        let prepared = loader.prepare_cell(code, &[]);
        serde_json::from_str(prepared.strip_prefix(PREPARED_CELL_PREFIX).expect("prefix"))
            .expect("payload")
    };
    let typed = "import type { T } from './t';\nlet x: T;";
    assert_eq!(
        payload(true, typed)["typescriptCode"],
        ";                            \nlet x   ;"
    );
    assert!(payload(false, typed).get("typescriptCode").is_none());
    assert!(payload(true, "let x = 1;").get("typescriptCode").is_none());
}

#[test]
fn erasure_keeps_every_remaining_token_in_place() {
    for (source, expected) in [
        ("let d!: number;", "let d         ;"),
        ("obj?.a!.b![0]!", "obj?.a .b [0] "),
        ("<number>x", "        x"),
        ("return<T>\n42;", "return+0,\n42;"),
        ("new Box<number>()", "new Box        ()"),
        (
            "import { type X, Y } from 'a';",
            "import {         Y } from 'a';",
        ),
        ("export interface I {}", ";                    "),
        (
            "function f(this: Foo, a?: B) {}",
            "function f(           a    ) {}",
        ),
        (
            "abstract class K<T> implements I {}",
            "         class K                 {}",
        ),
        (
            "class A { private static x = 1 }",
            "class A { ;       static x = 1 }",
        ),
        ("let s = '한글' as string;", "let s = '한글'          ;"),
        ("sql<User>`x`", "sql      `x`"),
        ("sql<A | B>`x`", "sql       `x`"),
        ("x as number\n(42)", "x;         \n(42)"),
        ("x as number\n[42]", "x;         \n[42]"),
        ("x as A | B\n[].at(0)", "x;        \n[].at(0)"),
        ("x as T[K]", "x        "),
        ("x as {\n a: 1 }", "x     \n       "),
    ] {
        assert_eq!(
            erase_typescript(source),
            TypeErasure::Erased(expected.into()),
            "{source}"
        );
    }
}

#[test]
fn a_multiline_assertion_cannot_silently_turn_into_a_bare_yield() {
    assert!(matches!(
        erase_typescript("function* g() { yield <number>\n42; }"),
        TypeErasure::Unsupported { .. }
    ));
}

#[test]
fn value_exports_are_not_erased_as_type_exports() {
    for code in [
        "export { type T, value };",
        "export { type as value };",
        "export default 42;",
    ] {
        assert!(
            matches!(
                erase_typescript(code),
                TypeErasure::Unsupported {
                    construct: "value export",
                    ..
                }
            ),
            "{code}"
        );
    }
}

#[test]
fn constructs_that_generate_code_are_named_with_their_position() {
    for (source, construct, line, column) in [
        ("1;\n  enum E { A }", "enum", 2, 3),
        ("'한';namespace N { }", "namespace", 1, 5),
        (
            "class P { constructor(private a: number) {} }",
            "constructor parameter property",
            1,
            23,
        ),
        ("import T = require('x');", "import = require()", 1, 1),
        ("export = foo;", "export =", 1, 1),
    ] {
        assert_eq!(
            erase_typescript(source),
            TypeErasure::Unsupported {
                construct,
                line,
                column
            },
            "{source}"
        );
    }
    assert_eq!(erase_typescript("const x = (1 +;"), TypeErasure::Invalid);
}
