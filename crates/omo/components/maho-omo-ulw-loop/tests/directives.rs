use crate::support;
use maho_ext_api::*;
use std::sync::Arc;
use ulw_loop_core::domain_types::UlwLoopPlan;
use ulw_loop_core::paths::UlwLoopScope;
use ulw_loop_core::plan_io::{read_ulw_loop_plan, write_plan};

fn plan() -> UlwLoopPlan {
    serde_json::from_value(serde_json::json!({
        "version": 1,
        "goals": [{
            "id": "G001", "title": "G001", "objective": "Do G001", "status": "pending", "attempt": 0,
            "createdAt": "2026-05-23T00:00:00.000Z", "updatedAt": "2026-05-23T00:00:00.000Z"
        }]
    }))
    .expect("a v1 plan")
}

fn context_in(cwd: &std::path::Path) -> ExtensionContext {
    let mut ctx = support::context();
    ctx.cwd = cwd.to_path_buf();
    ctx
}

fn component_api() -> ExtensionApi {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("loop", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    maho_omo_ulw_loop::index::UlwLoopComponent {
        evidence_env: None,
        read_status: Some(Arc::new(|_| {
            Box::pin(async {
                maho_omo_ulw_loop::omo_command::CommandResult {
                    code: 0,
                    stdout: r#"{"ok":true,"plan":{"goals":[]}}"#.into(),
                }
            })
        })),
        logger: None,
    }
    .register(&mut api);
    api
}

async fn submit(api: &mut ExtensionApi, ctx: &ExtensionContext, text: &str) -> String {
    let mut event = ExtensionEvent::Input(InputEvent {
        input_id: "id".into(),
        text: text.into(),
        images: None,
        source: InputSource::Interactive,
        streaming_behavior: None,
    });
    match api.registered.handlers[&EventKind::Input][0](&mut event, ctx)
        .await
        .expect("dispatch")
    {
        EventResult::Input(InputEventResult::Transform { text, .. }) => text,
        _ => panic!("expected a transformed prompt"),
    }
}

#[tokio::test]
async fn input_hook_applies_prompt_steer_directives_in_process_and_notes_the_outcome() {
    let dir = tempfile::tempdir().expect("dir");
    let scope = UlwLoopScope::new("session");
    write_plan(dir.path(), plan(), Some(&scope)).expect("write plan");
    let mut api = component_api();
    let ctx = context_in(dir.path());
    let prompt = "Please adjust.\nOMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Docs\",\"objective\":\"Do Docs\",\"evidence\":\"the user asked\",\"rationale\":\"more scope\",\"source\":\"agent\"}\nthanks";

    let text = submit(&mut api, &ctx, prompt).await;

    assert!(text.starts_with(prompt), "{text}");
    assert!(
        text.contains("Steering directives in this message"),
        "{text}"
    );
    assert!(text.contains(": applied."), "{text}");
    let plan = read_ulw_loop_plan(dir.path(), Some(&scope)).expect("plan");
    assert_eq!(
        plan.goals.len(),
        2,
        "{:?}",
        plan.goals
            .iter()
            .map(|g| g.title.clone())
            .collect::<Vec<_>>()
    );
    assert!(plan.goals.iter().any(|goal| goal.title == "Docs"));

    let retyped = submit(&mut api, &ctx, prompt).await;

    assert!(
        retyped.contains("already applied earlier; nothing changed."),
        "{retyped}"
    );
    assert_eq!(
        read_ulw_loop_plan(dir.path(), Some(&scope))
            .expect("plan")
            .goals
            .len(),
        2
    );
}
