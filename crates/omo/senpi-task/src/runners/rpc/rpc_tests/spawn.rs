//! `runners/rpc/spawn.test.ts`.

use std::collections::BTreeMap;
use std::path::{MAIN_SEPARATOR, Path};
use std::sync::Arc;

use crate::runners::rpc::spawn::{
    RpcSpawnRuntime, build_child_args, build_model_catalog_args, build_rpc_spawn,
    detect_bun_binary, resolve_child_session_dir, resolve_senpi_executable,
};
use crate::runners::types::RpcRunnerSpec;

const SESSION_DIR_ENV: &str = "SENPI_CODING_AGENT_SESSION_DIR";

fn base_spec() -> RpcRunnerSpec {
    let tmp = std::env::temp_dir();
    RpcRunnerSpec {
        task_id: "st_1a2b3c4d".to_string(),
        cwd: tmp.join("project").to_string_lossy().into_owned(),
        state_dir: tmp
            .join("project")
            .join(".omo")
            .join("senpi-task")
            .to_string_lossy()
            .into_owned(),
        prompt: "do the work".to_string(),
        ..RpcRunnerSpec::default()
    }
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

fn runtime(parent_env: BTreeMap<String, String>) -> RpcSpawnRuntime {
    RpcSpawnRuntime {
        is_bun_binary: false,
        exec_path: "/usr/bin/node".to_string(),
        platform: "linux".to_string(),
        parent_env,
        resolve_rpc_entry: Arc::new(|| "/rpc-entry.js".to_string()),
        resolve_senpi_executable: None,
        on_warning: None,
    }
}

fn no_executable(mut runtime: RpcSpawnRuntime) -> RpcSpawnRuntime {
    runtime.resolve_senpi_executable = Some(Arc::new(|_| None));
    runtime
}

fn with_executable(mut runtime: RpcSpawnRuntime, path: &str) -> RpcSpawnRuntime {
    let path = path.to_string();
    runtime.resolve_senpi_executable = Some(Arc::new(move |_| Some(path.clone())));
    runtime
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn extension_args(args: &[String]) -> Vec<String> {
    args.windows(2)
        .filter(|pair| pair[0] == "--extension")
        .map(|pair| pair[1].clone())
        .collect()
}

fn canonical(path: &Path) -> String {
    std::fs::canonicalize(path)
        .expect("canonical")
        .to_string_lossy()
        .into_owned()
}

fn relative_to_cwd(path: &Path) -> String {
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd")).expect("cwd canonical");
    let target = std::fs::canonicalize(path).expect("target canonical");
    let common = cwd
        .components()
        .zip(target.components())
        .take_while(|(left, right)| left == right)
        .count();
    let ups = cwd.components().count() - common;
    let mut relative = std::path::PathBuf::new();
    for _ in 0..ups {
        relative.push("..");
    }
    for component in target.components().skip(common) {
        relative.push(component);
    }
    relative.to_string_lossy().into_owned()
}

#[test]
fn given_a_bun_virtual_fs_url_when_detecting_then_it_reports_a_bun_binary() {
    assert!(detect_bun_binary("file:///$bunfs/root/index.js"));
    assert!(detect_bun_binary("file:///~BUN/root/index.js"));
    assert!(detect_bun_binary("file:///%7EBUN/root/index.js"));
}

#[test]
fn given_a_plain_file_url_when_detecting_then_it_is_not_a_bun_binary() {
    assert!(!detect_bun_binary("file:///Users/me/project/index.js"));
}

#[test]
fn given_a_state_dir_and_task_id_when_resolving_then_the_session_dir_nests_under_sessions_id() {
    let spec = base_spec();
    let dir = resolve_child_session_dir(&spec.state_dir, &spec.task_id);
    assert!(Path::new(&dir).is_absolute());
    let expected = Path::new(&spec.state_dir)
        .join("sessions")
        .join(&spec.task_id);
    assert!(dir.starts_with(&*expected.to_string_lossy()));
    assert!(dir.ends_with(MAIN_SEPARATOR));
}

#[test]
fn given_senpi_bin_pointing_at_an_existing_absolute_path_when_resolving_then_it_is_used_verbatim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let existing = dir.path().join("senpi");
    std::fs::write(&existing, "").expect("write");
    let existing = canonical(&existing);
    let resolved = resolve_senpi_executable(&runtime(env(&[("SENPI_BIN", &existing)])));
    assert_eq!(resolved, Some(existing));
}

#[test]
fn given_senpi_bin_pointing_at_a_missing_absolute_path_when_resolving_then_it_is_null() {
    let resolved =
        resolve_senpi_executable(&runtime(env(&[("SENPI_BIN", "/definitely/missing/senpi")])));
    assert_eq!(resolved, None);
}

#[test]
fn given_a_relative_senpi_bin_when_resolving_then_the_validated_executable_is_returned_as_a_canonical_absolute_path()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let executable = root.path().join("senpi");
    std::fs::write(&executable, "").expect("write");
    let override_path = relative_to_cwd(&executable);
    let resolved = resolve_senpi_executable(&runtime(env(&[("SENPI_BIN", &override_path)])))
        .expect("relative SENPI_BIN did not resolve");
    assert_eq!(resolved, canonical(&executable));
    assert!(Path::new(&resolved).is_absolute());
}

#[test]
fn given_a_relative_path_entry_when_resolving_then_the_validated_executable_is_returned_as_a_canonical_absolute_path()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let executable = root.path().join("senpi");
    std::fs::write(&executable, "").expect("write");
    let path_entry = relative_to_cwd(root.path());
    let resolved = resolve_senpi_executable(&runtime(env(&[("PATH", &path_entry)])))
        .expect("relative PATH entry did not resolve");
    assert_eq!(resolved, canonical(&executable));
    assert!(Path::new(&resolved).is_absolute());
}

#[test]
fn given_no_senpi_bin_and_an_empty_path_when_resolving_a_node_runtime_then_no_executable_is_found()
{
    assert_eq!(
        resolve_senpi_executable(&runtime(env(&[("PATH", "")]))),
        None
    );
}

#[test]
fn given_a_bun_runtime_whose_sibling_senpi_binary_is_absent_when_resolving_then_it_falls_through_instead_of_returning_a_missing_path()
 {
    let mut bun = runtime(BTreeMap::new());
    bun.is_bun_binary = true;
    bun.exec_path = "/opt/senpi/bin/bun".to_string();
    assert_eq!(resolve_senpi_executable(&bun), None);
}

#[test]
fn given_a_bun_runtime_with_an_existing_sibling_senpi_binary_when_resolving_then_that_sibling_is_chosen()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let sibling = root.path().join("senpi");
    std::fs::write(&sibling, "").expect("write");
    let mut bun = runtime(BTreeMap::new());
    bun.is_bun_binary = true;
    bun.exec_path = root.path().join("bun").to_string_lossy().into_owned();
    assert_eq!(resolve_senpi_executable(&bun), Some(canonical(&sibling)));
}

#[test]
fn given_a_spec_with_model_and_extensions_when_building_child_args_then_no_extensions_leads_each_e_follows_then_model()
 {
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        extensions: Some(strings(&["/tmp/a.ts", "/tmp/b.ts"])),
        ..base_spec()
    };
    let args = build_child_args(&spec);
    assert_eq!(
        args,
        strings(&[
            "--no-extensions",
            "--extension",
            "/tmp/a.ts",
            "--extension",
            "/tmp/b.ts",
            "--model",
            "omo-mock/mock-1"
        ])
    );
    let catalog_args = build_model_catalog_args(&spec);
    assert_eq!(extension_args(&catalog_args), extension_args(&args));
}

#[test]
fn given_a_dag_owned_spec_with_a_launcher_and_provider_when_building_child_and_catalog_args_then_both_use_provider_only_extensions()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let task_id = "st_dag_extension_parity";
    let launcher_extension = root.path().join("omo-launcher.js");
    let provider_extension = root.path().join("provider.js");
    let tasks = root.path().join("tasks");
    std::fs::create_dir_all(&tasks).expect("mkdir");
    std::fs::write(
        tasks.join(format!("{task_id}.json")),
        r#"{"owner":{"kind":"dag"}}"#,
    )
    .expect("write");
    let state_dir = root.path().join("children").join(task_id);
    let spec = RpcRunnerSpec {
        task_id: task_id.to_string(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        extensions: Some(vec![
            launcher_extension.to_string_lossy().into_owned(),
            provider_extension.to_string_lossy().into_owned(),
        ]),
        ..base_spec()
    };
    let child_extensions = extension_args(&build_child_args(&spec));
    let catalog_extensions = extension_args(&build_model_catalog_args(&spec));
    assert_eq!(
        child_extensions,
        vec![provider_extension.to_string_lossy().into_owned()]
    );
    assert_eq!(catalog_extensions, child_extensions);
}

#[test]
fn given_a_spec_with_neither_model_nor_extensions_when_building_child_args_then_only_no_extensions_is_present()
 {
    assert_eq!(
        build_child_args(&base_spec()),
        strings(&["--no-extensions"])
    );
}

fn args_for_variant(model: Option<&str>, variant: &str) -> Vec<String> {
    build_child_args(&RpcRunnerSpec {
        model: model.map(str::to_string),
        variant: Some(variant.to_string()),
        ..base_spec()
    })
}

#[test]
fn given_a_spec_with_a_valid_variant_when_building_child_args_then_thinking_follows_model() {
    assert_eq!(
        args_for_variant(Some("omo-mock/mock-1"), "xhigh"),
        strings(&[
            "--no-extensions",
            "--model",
            "omo-mock/mock-1",
            "--thinking",
            "xhigh"
        ])
    );
}

#[test]
fn given_a_spec_with_high_reasoning_effort_when_building_child_args_then_it_maps_to_senpi_high() {
    assert_eq!(
        args_for_variant(Some("omo-mock/mock-1"), "high"),
        strings(&[
            "--no-extensions",
            "--model",
            "omo-mock/mock-1",
            "--thinking",
            "high"
        ])
    );
}

#[test]
fn given_the_omo_json_reasoning_effort_none_as_variant_when_building_child_args_then_it_maps_to_senpi_off()
 {
    assert_eq!(
        args_for_variant(None, "none"),
        strings(&["--no-extensions", "--thinking", "off"])
    );
}

#[test]
fn given_an_unknown_variant_when_building_child_args_then_no_thinking_flag_is_emitted() {
    assert_eq!(
        args_for_variant(Some("omo-mock/mock-1"), "ultra"),
        strings(&["--no-extensions", "--model", "omo-mock/mock-1"])
    );
}

fn windows_runtime(path: &Path) -> RpcSpawnRuntime {
    RpcSpawnRuntime {
        is_bun_binary: false,
        exec_path: "C:\\Program Files\\nodejs\\node.exe".to_string(),
        platform: "win32".to_string(),
        parent_env: env(&[("PATH", &path.to_string_lossy())]),
        resolve_rpc_entry: Arc::new(|| "/fallback/rpc-entry.js".to_string()),
        resolve_senpi_executable: None,
        on_warning: None,
    }
}

fn write_package_cli(root: &Path) -> std::path::PathBuf {
    let cli = root
        .join("node_modules")
        .join("@code-yeongyu")
        .join("senpi")
        .join("dist")
        .join("cli.js");
    std::fs::create_dir_all(cli.parent().expect("cli dir")).expect("mkdir");
    std::fs::write(&cli, "").expect("write cli");
    cli
}

#[test]
fn given_a_windows_npm_senpi_installation_when_building_an_rpc_child_then_node_launches_the_npm_package_cli_without_shell_forwarding()
 {
    let npm_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(npm_dir.path().join("senpi.cmd"), "@echo off\n").expect("shim");
    let cli = write_package_cli(npm_dir.path());
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(&spec, &windows_runtime(npm_dir.path()));
    assert_eq!(descriptor.command, "C:\\Program Files\\nodejs\\node.exe");
    let mut expected = vec![canonical(&cli)];
    expected.extend(strings(&[
        "--mode",
        "rpc",
        "--no-extensions",
        "--model",
        "omo-mock/mock-1",
    ]));
    let mut actual = descriptor.args;
    actual[0] = canonical(Path::new(&actual[0]));
    assert_eq!(actual, expected);
}

#[test]
fn given_a_project_local_node_modules_bin_senpi_shim_when_building_an_rpc_child_then_node_launches_its_package_cli_without_rpc_entry_fallback()
 {
    let root = tempfile::tempdir().expect("tempdir");
    let shim_dir = root.path().join("node_modules").join(".bin");
    std::fs::create_dir_all(&shim_dir).expect("mkdir");
    std::fs::write(shim_dir.join("senpi.cmd"), "@echo off\n").expect("shim");
    let cli = write_package_cli(root.path());
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(&spec, &windows_runtime(&shim_dir));
    assert_eq!(descriptor.command, "C:\\Program Files\\nodejs\\node.exe");
    assert_eq!(canonical(Path::new(&descriptor.args[0])), canonical(&cli));
    assert!(
        !descriptor
            .args
            .contains(&"/fallback/rpc-entry.js".to_string())
    );
}

#[test]
fn given_a_resolvable_senpi_executable_when_building_then_it_spawns_the_executable_in_rpc_mode() {
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        extensions: Some(strings(&["/tmp/mock.ts"])),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(
        &spec,
        &with_executable(runtime(BTreeMap::new()), "/opt/homebrew/bin/senpi"),
    );
    assert_eq!(descriptor.command, "/opt/homebrew/bin/senpi");
    assert_eq!(descriptor.args[0], "--mode");
    assert_eq!(descriptor.args[1], "rpc");
    for expected in ["--model", "omo-mock/mock-1", "--extension", "/tmp/mock.ts"] {
        assert!(descriptor.args.contains(&expected.to_string()));
    }
    assert!(!descriptor.args.iter().any(|arg| arg.contains("rpc-entry")));
}

#[test]
fn given_a_bun_runtime_with_a_resolvable_sibling_executable_when_building_then_the_sibling_binary_runs_rpc_mode_with_threaded_args()
 {
    let sibling = Path::new("/opt/senpi/bin").join("senpi");
    let mut bun = with_executable(runtime(BTreeMap::new()), &sibling.to_string_lossy());
    bun.is_bun_binary = true;
    bun.exec_path = "/opt/senpi/bin/bun".to_string();
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(&spec, &bun);
    assert_eq!(descriptor.command, sibling.to_string_lossy());
    assert_eq!(
        descriptor.args,
        strings(&[
            "--mode",
            "rpc",
            "--no-extensions",
            "--model",
            "omo-mock/mock-1"
        ])
    );
    assert_eq!(descriptor.cwd, base_spec().cwd);
}

#[test]
fn given_no_resolvable_executable_when_building_then_it_falls_back_to_exec_path_plus_rpc_entry_still_threading_child_args()
 {
    let mut fallback = no_executable(runtime(BTreeMap::new()));
    fallback.resolve_rpc_entry =
        Arc::new(|| "/pkg/@code-yeongyu/senpi/dist/rpc-entry.js".to_string());
    let spec = RpcRunnerSpec {
        model: Some("omo-mock/mock-1".to_string()),
        extensions: Some(strings(&["/tmp/mock.ts"])),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(&spec, &fallback);
    assert_eq!(descriptor.command, "/usr/bin/node");
    assert_eq!(
        descriptor.args,
        strings(&[
            "/pkg/@code-yeongyu/senpi/dist/rpc-entry.js",
            "--no-extensions",
            "--extension",
            "/tmp/mock.ts",
            "--model",
            "omo-mock/mock-1"
        ])
    );
}

#[test]
fn given_a_parent_env_when_building_then_the_child_gets_an_isolated_session_dir_and_inherits_parent_vars_untouched()
 {
    let parent_env = env(&[
        ("PATH", "/usr/bin"),
        ("HOME", "/Users/me"),
        ("ANTHROPIC_API_KEY", "secret"),
    ]);
    let spec = base_spec();
    let descriptor = build_rpc_spawn(&spec, &no_executable(runtime(parent_env.clone())));
    let session_dir = descriptor.env.get(SESSION_DIR_ENV).expect("session dir");
    let expected = Path::new(&spec.state_dir)
        .join("sessions")
        .join(&spec.task_id);
    assert!(session_dir.starts_with(&*expected.to_string_lossy()));
    let home = std::env::var("HOME").unwrap_or_default();
    assert!(!session_dir.starts_with(&*Path::new(&home).join(".senpi").to_string_lossy()));
    assert_eq!(
        descriptor.env.get("PATH").map(String::as_str),
        Some("/usr/bin")
    );
    assert_eq!(
        descriptor.env.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("secret")
    );
    assert_eq!(descriptor.env.get("SENPI_CODING_AGENT_DIR"), None);
    assert!(!parent_env.contains_key(SESSION_DIR_ENV));
}

#[test]
fn given_a_generic_child_spawned_by_a_member_when_building_then_member_identity_and_extension_do_not_leak()
 {
    let member_extension = "/tmp/omo-member.js";
    let provider_extension = "/tmp/provider.js";
    let spec = RpcRunnerSpec {
        extensions: Some(strings(&[member_extension, provider_extension])),
        ..base_spec()
    };
    let parent = env(&[
        ("PATH", "/usr/bin"),
        (
            "SENPI_TASK_MEMBER",
            "11111111-1111-4111-8111-111111111111::alice",
        ),
        ("SENPI_TASK_MEMBER_TASK_ID", "st_00000001"),
        ("SENPI_TASK_TEAM_CONFIG", "{\"members\":[\"alice\"]}"),
    ]);
    let descriptor = build_rpc_spawn(&spec, &no_executable(runtime(parent)));
    for name in [
        "SENPI_TASK_MEMBER",
        "SENPI_TASK_MEMBER_TASK_ID",
        "SENPI_TASK_TEAM_CONFIG",
    ] {
        assert_eq!(descriptor.env.get(name), None, "{name} leaked");
    }
    assert!(!descriptor.args.contains(&member_extension.to_string()));
    assert!(descriptor.args.contains(&provider_extension.to_string()));
}

#[test]
fn given_member_extension_env_w2mem_when_building_then_identity_config_and_task_id_reach_the_child_without_overriding_isolation()
 {
    let member_env = env(&[
        (
            "SENPI_TASK_MEMBER",
            "11111111-1111-4111-8111-111111111111::alice",
        ),
        ("SENPI_TASK_MEMBER_TASK_ID", "st_00000001"),
        ("SENPI_TASK_TEAM_CONFIG", "{\"members\":[\"alice\"]}"),
        ("SENPI_CODING_AGENT_SESSION_DIR", "/untrusted/override"),
    ]);
    let spec = RpcRunnerSpec {
        extensions: Some(strings(&["/tmp/omo-member.js"])),
        member_env: Some(member_env.clone()),
        ..base_spec()
    };
    let descriptor = build_rpc_spawn(&spec, &no_executable(runtime(env(&[("PATH", "/usr/bin")]))));
    for name in [
        "SENPI_TASK_MEMBER",
        "SENPI_TASK_MEMBER_TASK_ID",
        "SENPI_TASK_TEAM_CONFIG",
    ] {
        assert_eq!(descriptor.env.get(name), member_env.get(name));
    }
    assert_eq!(
        descriptor.env.get(SESSION_DIR_ENV),
        Some(&resolve_child_session_dir(&spec.state_dir, &spec.task_id))
    );
    assert!(descriptor.args.contains(&"/tmp/omo-member.js".to_string()));
}

#[test]
fn given_senpi_hides_rpc_entry_from_node_exports_when_building_a_fallback_spawn_then_it_uses_the_physical_dist_entry()
 {
    // `spawn-node-runtime.test.ts` bundles `spawn.ts` for Node, runs the fallback under `node`, and
    // asserts the resolved entry is the physical `dist/rpc-entry.js` rather than a Node export. The
    // Rust host is not a Node process, so the same fact is pinned on the descriptor the *default*
    // runtime builds: the fallback entry is the physical dist file, not a package export.
    let fallback = RpcSpawnRuntime {
        parent_env: env(&[("PATH", "")]),
        resolve_senpi_executable: Some(Arc::new(|_| None)),
        ..RpcSpawnRuntime::default()
    };
    let spec = RpcRunnerSpec {
        task_id: "st_node_runtime".to_string(),
        cwd: std::env::current_dir()
            .expect("cwd")
            .to_string_lossy()
            .into_owned(),
        state_dir: "/tmp/st_node_runtime".to_string(),
        prompt: "READY".to_string(),
        ..RpcRunnerSpec::default()
    };
    let descriptor = build_rpc_spawn(&spec, &fallback);
    let entry = descriptor.args.first().expect("rpc entry argument");
    assert!(
        entry.replace('\\', "/").ends_with("dist/rpc-entry.js"),
        "expected the physical dist entry, got {entry}"
    );
}

#[test]
fn child_args_pass_permission_preset_only_when_explicit() {
    // A default parent hands its children no preset (`permission_preset: None`), so they use the default guarded preset.
    let default_args = build_child_args(&base_spec());
    assert!(!default_args.iter().any(|arg| arg == "--permission-preset"));

    let explicit = RpcRunnerSpec {
        permission_preset: Some("full-access".to_string()),
        ..base_spec()
    };
    let args = build_child_args(&explicit);
    let at = args
        .iter()
        .position(|arg| arg == "--permission-preset")
        .expect("flag present");
    assert_eq!(args[at + 1], "full-access");
}

#[test]
fn delegating_trace_replaces_inherited_trace_and_missing_trace_strips_it() {
    use crate::runners::rpc::spawn::TRACEPARENT_ENV;
    let runtime = no_executable(runtime(env(&[(TRACEPARENT_ENV, "stale")])));
    let mut spec = base_spec();
    spec.member_env = Some(env(&[(TRACEPARENT_ENV, "also-stale")]));
    assert!(
        !build_rpc_spawn(&spec, &runtime)
            .env
            .contains_key(TRACEPARENT_ENV)
    );
    spec.traceparent = Some("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".into());
    assert_eq!(
        build_rpc_spawn(&spec, &runtime).env.get(TRACEPARENT_ENV),
        spec.traceparent.as_ref()
    );
}

// ---- runners/rpc/spawn-ancestry.test.ts (#10782) ----

const PINNED: &str = "2026.10.25-2";
const OLDER: &str = "2026.10.24-3";

fn ancestry_spec() -> RpcRunnerSpec {
    RpcRunnerSpec {
        task_id: "worker-task".into(),
        cwd: "/synthetic/work".into(),
        state_dir: "/synthetic/state".into(),
        prompt: "work".into(),
        parent_session_id: Some("nested-parent".into()),
        root_session_id: Some("tree-root".into()),
        ..RpcRunnerSpec::default()
    }
}

/// A SENPI_BIN target: the CLI inside an installed package whose manifest carries `version`, or a
/// bare file when `version` is `None`.
fn senpi_bin(root: &Path, version: Option<&str>) -> String {
    match version {
        None => {
            let bare = root.join("senpi");
            std::fs::write(&bare, "").expect("bare bin");
            canonical(&bare)
        }
        Some(version) => {
            let pkg = root
                .join("node_modules")
                .join("@code-yeongyu")
                .join("senpi");
            std::fs::create_dir_all(pkg.join("dist")).expect("pkg dir");
            std::fs::write(
                pkg.join("package.json"),
                serde_json::json!({"name": "@code-yeongyu/senpi", "version": version}).to_string(),
            )
            .expect("manifest");
            std::fs::write(pkg.join("dist").join("cli.js"), "").expect("cli");
            canonical(&pkg.join("dist").join("cli.js"))
        }
    }
}

#[test]
fn given_a_windows_npm_shim_on_an_older_engine_when_the_ancestry_is_dropped_then_the_warning_names_the_cli()
 {
    // omo 07f062a8a2: the shim launches `node <cli.js>`, and its first prefix arg is the Senpi
    // CLI, whose version this is - so the warning names the CLI, not the node binary.
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    use std::sync::Mutex;
    let npm_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(npm_dir.path().join("senpi.cmd"), "@echo off\n").expect("shim");
    let cli = write_package_cli(npm_dir.path());
    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&warnings);
    let mut runtime = windows_runtime(npm_dir.path());
    runtime.on_warning = Some(Arc::new(move |message| {
        sink.lock().expect("warnings").push(message);
    }));
    let descriptor = build_rpc_spawn_for_engine(&ancestry_spec(), &runtime, None);
    assert!(!descriptor.args.iter().any(|arg| arg == "--spawned-by"));
    let expected_cli = canonical(&cli);
    let warnings = warnings.lock().expect("warnings");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("launching {expected_cli} without --spawned-by")),
        "the warning names the shim's CLI, not node: {}",
        warnings[0]
    );
    assert!(!warnings[0].contains("node.exe"), "{}", warnings[0]);
}

#[test]
fn cli_spawn_sends_spawned_by_only_when_the_launched_engine_accepts_it() {
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    // (running engine version, SENPI_BIN manifest: None = no bin, Some(None) = bare file, accepts)
    let rows = [
        (Some(PINNED), None, true),
        (Some(OLDER), None, false),
        (Some(PINNED), Some(Some(OLDER)), false),
        (Some(OLDER), Some(Some(PINNED)), true),
        (None, None, false),
        (Some(PINNED), Some(None), false),
    ];
    for (running, bin, accepts) in rows {
        let dir = tempfile::tempdir().expect("scratch");
        let bin = bin.map(|version| senpi_bin(dir.path(), version));
        let parent_env = match &bin {
            Some(bin) => env(&[("SENPI_BIN", bin), ("PATH", "")]),
            None => env(&[("PATH", "")]),
        };
        let mut runtime = runtime(parent_env);
        runtime.resolve_rpc_entry = Arc::new(|| "/synthetic/rpc-entry.js".to_string());
        if bin.is_none() {
            runtime = no_executable(runtime);
        }
        let descriptor = build_rpc_spawn_for_engine(&ancestry_spec(), &runtime, running);
        match &bin {
            None => assert_eq!(descriptor.args[0], "/synthetic/rpc-entry.js"),
            Some(bin) => assert_eq!(&descriptor.command, bin),
        }
        let flags = descriptor
            .args
            .iter()
            .filter(|arg| *arg == "--spawned-by")
            .count();
        assert_eq!(flags, usize::from(accepts), "{running:?} {bin:?}");
        if accepts {
            let index = descriptor
                .args
                .iter()
                .position(|arg| arg == "--spawned-by")
                .expect("flag");
            let encoded: serde_json::Value =
                serde_json::from_str(&descriptor.args[index + 1]).expect("ancestry JSON");
            assert_eq!(
                encoded,
                serde_json::json!({"parentSessionId": "nested-parent", "rootSessionId": "tree-root", "taskId": "worker-task"})
            );
        }
    }
}

#[test]
fn an_ancestry_required_child_with_an_unproven_engine_is_not_spawned() {
    use crate::runners::RunnerFailureKind;
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    use crate::runners::rpc_process::{RpcProcessRunner, RpcProcessRunnerOptions};

    for version in [None, Some("dev-build"), Some("2026.10.25-2")] {
        let runtime = no_executable(runtime(env(&[("PATH", "")])));
        let runner = RpcProcessRunner::new(RpcProcessRunnerOptions {
            build_spawn: Some(Arc::new(move |spec| {
                build_rpc_spawn_for_engine(spec, &runtime, version)
            })),
            model_admission: Some(Arc::new(|_| Ok(()))),
            spawn_child: Some(Arc::new(|_| panic!("an unproven child must not spawn"))),
            ..RpcProcessRunnerOptions::default()
        });
        let mut spec = ancestry_spec();
        spec.require_ancestry = true;
        let failure = runner.start(&spec).err().expect("launch refused");
        assert_eq!(
            failure.kind,
            RunnerFailureKind::ModelUnavailable,
            "{version:?}"
        );
        assert!(
            failure
                .message
                .contains("task.allowedProviders is set in omo.json"),
            "{version:?}: {}",
            failure.message
        );
    }

    let runtime = no_executable(runtime(env(&[("PATH", "")])));
    let mut spec = ancestry_spec();
    spec.require_ancestry = true;
    let descriptor = build_rpc_spawn_for_engine(&spec, &runtime, Some("2026.12.16-9"));
    assert!(descriptor.ancestry_refusal.is_none());
    assert!(descriptor.args.iter().any(|arg| arg == "--spawned-by"));
}

#[test]
fn cli_spawn_omits_spawned_by_when_the_task_has_no_parent_session() {
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    let dir = tempfile::tempdir().expect("scratch");
    let executable = senpi_bin(dir.path(), Some(PINNED));
    let runtime = runtime(env(&[("SENPI_BIN", &executable), ("PATH", "")]));
    let mut spec = ancestry_spec();
    spec.parent_session_id = None;
    let descriptor = build_rpc_spawn_for_engine(&spec, &runtime, Some(PINNED));
    assert!(!descriptor.args.iter().any(|arg| arg == "--spawned-by"));
}

#[test]
fn a_dropped_spawned_by_on_the_cli_path_names_the_target_and_version() {
    // omo 234e7d30b6 (#11352): the CLI spawn path reports one warning naming the launch
    // target and engine version when the flag is dropped.
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    use std::sync::Mutex;
    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&warnings);
    let mut runtime = runtime(env(&[("PATH", "")]));
    runtime.resolve_rpc_entry = Arc::new(|| "/synthetic/rpc-entry.js".to_string());
    runtime.on_warning = Some(Arc::new(move |message| {
        sink.lock().expect("warnings").push(message);
    }));
    let runtime = no_executable(runtime);
    let descriptor = build_rpc_spawn_for_engine(&ancestry_spec(), &runtime, None);
    assert!(!descriptor.args.iter().any(|arg| arg == "--spawned-by"));
    let warnings = warnings.lock().expect("warnings");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("launching /synthetic/rpc-entry.js without --spawned-by"),
        "{}",
        warnings[0]
    );
    assert!(warnings[0].contains("unknown"), "{}", warnings[0]);
}

#[test]
fn an_accepted_spawned_by_emits_no_warning() {
    use crate::runners::rpc::spawn::build_rpc_spawn_for_engine;
    use std::sync::Mutex;
    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&warnings);
    let mut runtime = runtime(env(&[("PATH", "")]));
    runtime.resolve_rpc_entry = Arc::new(|| "/synthetic/rpc-entry.js".to_string());
    runtime.on_warning = Some(Arc::new(move |message| {
        sink.lock().expect("warnings").push(message);
    }));
    let runtime = no_executable(runtime);
    let _descriptor = build_rpc_spawn_for_engine(&ancestry_spec(), &runtime, Some(PINNED));
    assert!(warnings.lock().expect("warnings").is_empty());
}

#[test]
fn a_dropped_spawned_by_without_a_sink_reaches_the_debug_log() {
    // The production builders (the CLI's native runtime, a runner without a sink) wire no
    // `on_warning`; the warning must still surface. The logger hook is process-wide, so the
    // capture goes through the crate's serializing guard (`capture_shared_log`).
    use crate::runners::rpc::spawn::{SPAWN_WARNING_LOG, build_rpc_spawn_for_engine};
    let mut runtime = runtime(env(&[("PATH", "")]));
    runtime.resolve_rpc_entry = Arc::new(|| "/synthetic/production-entry.js".to_string());
    let runtime = no_executable(runtime);
    assert!(runtime.on_warning.is_none());
    let (descriptor, logged) = crate::test_support::capture_shared_log(SPAWN_WARNING_LOG, || {
        build_rpc_spawn_for_engine(&ancestry_spec(), &runtime, None)
    });
    assert!(!descriptor.args.iter().any(|arg| arg == "--spawned-by"));
    assert!(
        logged
            .iter()
            .any(|data| data["message"].as_str().is_some_and(|line| line
                .contains("launching /synthetic/production-entry.js without --spawned-by"))),
        "{logged:?}"
    );
}

#[test]
fn try_build_rpc_spawn_refuses_when_ancestry_is_required_and_cannot_be_recorded() {
    use crate::runners::rpc::spawn::try_build_rpc_spawn_for_engine;
    let runtime = no_executable(runtime(env(&[("PATH", "")])));
    let mut spec = ancestry_spec();
    spec.require_ancestry = true;

    let ok = try_build_rpc_spawn_for_engine(&spec, &runtime, Some("2026.10.25-1"))
        .expect("accepting engine with ancestry");
    assert!(ok.args.iter().any(|arg| arg == "--spawned-by"));

    let old_err = try_build_rpc_spawn_for_engine(&spec, &runtime, Some("2026.10.24-3"))
        .expect_err("older engine must be refused when require_ancestry is set");
    assert!(
        old_err
            .failure
            .message
            .contains("does not accept --spawned-by"),
        "{}",
        old_err.failure.message
    );

    spec.parent_session_id = None;
    spec.root_session_id = None;
    let missing_err = try_build_rpc_spawn_for_engine(&spec, &runtime, Some("2026.10.25-1"))
        .expect_err("missing ancestry must be refused when require_ancestry is set");
    assert!(
        missing_err
            .failure
            .message
            .contains("no parent or root session ID"),
        "{}",
        missing_err.failure.message
    );
}
