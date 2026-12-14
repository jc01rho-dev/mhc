use std::sync::Arc;

struct Fixture {
    dir: tempfile::TempDir,
    cli_skill: String,
    cli_prompt: String,
    discovered_skill: String,
    discovered_prompt: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("isolated SDK");
    let write = |path: std::path::PathBuf, content: &str| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, content).expect("write");
        path.to_string_lossy().into_owned()
    };
    std::fs::write(dir.path().join("AGENTS.md"), "GRANTS_CONTEXT_FIXTURE").expect("context file");
    let cli_skill = write(
        dir.path().join("cli").join("cli-skill").join("SKILL.md"),
        "---\nname: cli-skill\ndescription: CLI skill\n---\nCLI.",
    );
    let cli_prompt = write(
        dir.path().join("cli").join("cli-prompt.md"),
        "---\ndescription: CLI prompt\n---\nCLI",
    );
    let discovered_skill = write(
        dir.path().join("ext").join("ext-skill").join("SKILL.md"),
        "---\nname: ext-skill\ndescription: Discovered skill\n---\nExt.",
    );
    let discovered_prompt = write(
        dir.path().join("ext").join("ext-prompt.md"),
        "---\ndescription: Discovered prompt\n---\nExt",
    );
    Fixture {
        dir,
        cli_skill,
        cli_prompt,
        discovered_skill,
        discovered_prompt,
    }
}

async fn open_with_explicit_and_discovered_resources(
    fixture: &Fixture,
    session_grants: Option<Vec<String>>,
) -> maho_core::agent_session::AgentSession {
    let cwd = fixture.dir.path().to_string_lossy().into_owned();
    let skill = fixture.discovered_skill.clone();
    let prompt = fixture.discovered_prompt.clone();
    let factory = maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: "grants-discover-fixture".to_owned(),
        source_info: Default::default(),
        factory: Arc::new(move |api| {
            let skill = skill.clone();
            let prompt = prompt.clone();
            api.on(
                maho_ext_api::EventKind::ResourcesDiscover,
                Arc::new(move |_, _| {
                    let skill = skill.clone();
                    let prompt = prompt.clone();
                    Box::pin(async move {
                        Ok(maho_ext_api::EventResult::ResourcesDiscover(
                            maho_ext_api::ResourcesDiscoverResult {
                                prompt_paths: vec![prompt.into()],
                                skill_paths: vec![skill.into()],
                                ..Default::default()
                            },
                        ))
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }),
    };
    let model = serde_json::from_value(serde_json::json!({
        "id":"fixture","name":"fixture","api":"faux","provider":"faux","baseUrl":"",
        "reasoning":false,"input":[],"contextWindow":128000,"maxTokens":4096,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    }))
    .expect("model");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        maho_core::sdk::create_agent_session(maho_core::sdk::CreateAgentSessionOptions {
            cwd: Some(cwd.clone()),
            agent_dir: Some(
                fixture
                    .dir
                    .path()
                    .join("agent")
                    .to_string_lossy()
                    .into_owned(),
            ),
            model: Some(model),
            session_manager: Some(maho_core::session_manager::SessionManager::in_memory(
                &cwd, None, None,
            )),
            tools: Some(Vec::new()),
            resource_inputs: maho_core::resource_loader::ResourceLoaderInputs {
                additional_skill_paths: vec![fixture.cli_skill.clone()],
                additional_prompt_template_paths: vec![fixture.cli_prompt.clone()],
                ..Default::default()
            },
            extension_factories: vec![factory],
            session_grants,
            ..Default::default()
        }),
    )
    .await
    .expect("bounded SDK startup")
    .expect("SDK session")
    .session
}

fn names(grants: &[&str]) -> Option<Vec<String>> {
    Some(grants.iter().map(|name| (*name).to_owned()).collect())
}

/// senpi#7944 review HIGH 1 and 2: each resource is withheld by its own grant from the first load, whichever path
/// supplies it.
#[tokio::test]
async fn a_session_built_under_grants_withholds_each_resource_whatever_path_supplies_it() {
    let fixture = fixture();
    for (grants, context, skills, templates) in [
        (None, true, true, true),
        (names(&[]), false, false, false),
        (names(&["context.files"]), true, false, false),
        (names(&["skills"]), false, true, false),
        (names(&["prompt_templates"]), false, false, true),
        (
            names(&["context.files", "skills", "prompt_templates"]),
            true,
            true,
            true,
        ),
    ] {
        let session = open_with_explicit_and_discovered_resources(&fixture, grants.clone()).await;
        let skill_names: Vec<String> = session
            .loaded_skills()
            .unwrap_or_default()
            .skills
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        let template_names: Vec<String> = session
            .prompt_templates()
            .into_iter()
            .map(|template| template.name)
            .collect();
        for name in ["cli-skill", "ext-skill"] {
            assert_eq!(
                skill_names.iter().any(|listed| listed == name),
                skills,
                "{grants:?}: {name}"
            );
        }
        for name in ["cli-prompt", "ext-prompt"] {
            assert_eq!(
                template_names.iter().any(|listed| listed == name),
                templates,
                "{grants:?}: {name}"
            );
        }
        assert_eq!(
            session.system_prompt().contains("GRANTS_CONTEXT_FIXTURE"),
            context,
            "{grants:?}: context file in the system prompt"
        );
        assert_eq!(
            session
                .project_context_files()
                .iter()
                .any(|file| file.content == "GRANTS_CONTEXT_FIXTURE"),
            context,
            "{grants:?}: context files"
        );
        assert_eq!(session.session_grants().is_some(), grants.is_some());
        session.dispose().await;
    }
}
