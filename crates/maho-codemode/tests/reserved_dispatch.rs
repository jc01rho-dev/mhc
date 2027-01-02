use maho_codemode::bridges::{
    agent_bridge::AgentBridge, output_bridge::OutputExecuteTool, reserved_dispatch::*,
    schema_bridge::EvalSchemaToolInfo,
};
use maho_ext_api::{AgentToolResult, ExecuteToolFuture, ExecuteToolOptions};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
struct Fixture;
impl OutputExecuteTool for Fixture {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: Value,
        _: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        Box::pin(async { Ok(AgentToolResult::text("transcript")) })
    }
}
async fn run(
    name: &str,
    args: Value,
    tools: Option<&[EvalSchemaToolInfo]>,
) -> Result<Value, ReservedDispatchError> {
    run_with(name, args, tools, None).await
}

async fn run_with(
    name: &str,
    args: Value,
    tools: Option<&[EvalSchemaToolInfo]>,
    resolve_secret_for_fill: Option<SecretFillResolver>,
) -> Result<Value, ReservedDispatchError> {
    run_reserved_tool(
        name,
        ReservedDispatchContext {
            binding_cell: None,
            cell_token: None,
            call_id: "call",
            args: &args,
            executor: &Fixture,
            task_tool_name: "task",
            task_output_tool_name: "task_output",
            tools,
            execute_options: ExecuteToolOptions::default(),
            emit_status: None,
            agent_bridge: &AgentBridge::default(),
            environments: None,
            resolve_secret_for_fill,
        },
    )
    .await
}

// senpi secret-fill-dispatch.test.ts (senpi#7945): the reserved fill tool answers the session's resolution,
// and a caller without the session's hook is answered `unavailable`.
#[tokio::test]
async fn secret_fill_reaches_the_sessions_resolver_and_answers_unavailable_without_one() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let resolver: SecretFillResolver = Arc::new(move |request, _signal| {
        recorded
            .lock()
            .unwrap()
            .push((request.reference.clone(), request.origin.clone()));
        Box::pin(async { Ok(maho_ext_api::SecretFillResolution::Value("493817".into())) })
    });
    assert!(is_reserved_tool_name("__secret_fill__"));
    let answer = run_with(
        "__secret_fill__",
        json!({"ref":"typevault://mail-otp/abc","origin":"https://accounts.example.com"}),
        None,
        Some(resolver),
    )
    .await
    .unwrap();
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(answer["value"], json!("493817"));
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [(
            "typevault://mail-otp/abc".to_owned(),
            "https://accounts.example.com".to_owned()
        )]
    );
    let unavailable = run(
        "__secret_fill__",
        json!({"ref":"typevault://mail-otp/abc","origin":"https://accounts.example.com"}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(unavailable["ok"], json!(false));
    assert_eq!(unavailable["code"], json!("unavailable"));
}

// senpi#7945: the value reaches only the requesting library. The dispatch answer is the one place it
// appears, and nowhere in it is the reference mistaken for a value or a value echoed under another key.
#[tokio::test]
async fn a_resolved_value_appears_only_in_the_fill_answer() {
    let resolver: SecretFillResolver = Arc::new(|_, _| {
        Box::pin(async { Ok(maho_ext_api::SecretFillResolution::Value("493817".into())) })
    });
    let answer = run_with(
        "__secret_fill__",
        json!({"ref":"typevault://mail-otp/abc","origin":"https://accounts.example.com"}),
        None,
        Some(resolver),
    )
    .await
    .unwrap();
    assert_eq!(answer, json!({"ok": true, "value": "493817"}));
    // A refusal never carries the value, and never the reference either: upstream sends `{ok, code}` only.
    let refused = run_with(
        "__secret_fill__",
        json!({"ref":"typevault://mail-otp/abc","origin":"https://accounts.example.com"}),
        None,
        Some(Arc::new(|_, _| {
            Box::pin(async {
                Ok(maho_ext_api::SecretFillResolution::Refused(
                    maho_ext_api::SecretResolutionCode::Resolver(
                        maho_ext_api::SecretResolverCode::NotAllowed,
                    ),
                ))
            })
        })),
    )
    .await
    .unwrap();
    assert_eq!(refused, json!({"ok": false, "code": "not_allowed"}));
    assert!(!refused.to_string().contains("typevault"), "{refused}");
}
#[tokio::test]
async fn routes_all_reserved_tools() {
    assert_eq!(
        run("__agent__", json!({"prompt":"x"}), None).await.unwrap(),
        json!({"text":"transcript"})
    );
    assert_eq!(
        run("__output__", json!({"ids":["st_ab"]}), None)
            .await
            .unwrap(),
        json!("transcript")
    );
    assert_eq!(
        run("__schema__", json!({}), Some(&[])).await.unwrap(),
        json!({"tools":[]})
    );
}
#[tokio::test]
async fn unavailable_catalog_and_nonreserved_name_are_errors() {
    assert!(matches!(
        run("__schema__", json!({}), None).await,
        Err(ReservedDispatchError::SchemaUnavailable)
    ));
    assert!(matches!(
        run("read", json!({}), None).await,
        Err(ReservedDispatchError::NotReserved(_))
    ));
    assert!(is_reserved_tool_name("__output__"));
    assert!(!is_reserved_tool_name("read"));
}
