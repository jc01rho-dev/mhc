//! Upstream `thread/endpoint-registry.test.ts`: the registry mirror lists one entry per layout-2
//! endpoint directory, names the file that identified each socket, keeps a `tui` endpoint's kind,
//! and reads the session claims a directory holds.

use std::collections::BTreeMap;
use std::fs;

use maho_omo_gateway::thread::endpoint_registry::{
    EndpointIdentitySource, EndpointKind, RegistryEndpoint, claimed_session_paths,
    control_socket_secret_path, is_tui_control_socket, list_registry_endpoints,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

/// A layout-2 registry root under `dir`, the flat `rpc-host-daemon` directory the engine writes.
fn registry_root(dir: &tempfile::TempDir) -> String {
    let root = dir.path().to_str().expect("registry root path").to_owned();
    fs::create_dir_all(format!("{root}/rpc-host-daemon")).expect("registry root");
    fs::write(
        format!("{root}/rpc-host-daemon/layout.json"),
        r#"{"layout":2}"#,
    )
    .expect("layout marker");
    root
}

/// One endpoint directory; `name` must be the hash the engine derives from `socket`.
fn write_endpoint(root: &str, name: &str, files: &[(&str, Value)]) -> String {
    let dir = format!("{root}/rpc-host-daemon/{name}");
    fs::create_dir_all(&dir).expect("endpoint directory");
    for (file, content) in files {
        fs::write(
            format!("{dir}/{file}"),
            serde_json::to_string(content).expect("record json"),
        )
        .expect("record file");
    }
    dir
}

fn by_socket(listed: &[RegistryEndpoint]) -> BTreeMap<String, &RegistryEndpoint> {
    listed
        .iter()
        .filter_map(|entry| Some((entry.socket.clone()?, entry)))
        .collect()
}

/// A pid that is provably gone: a child reaped before the registry is listed.
#[cfg(unix)]
fn dead_pid() -> u64 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn dead child");
    let pid = child.id();
    child.wait().expect("wait for dead child");
    u64::from(pid)
}

/// A `tui` endpoint directory named by `socket`'s hash, with `generations/<instance>/host.pid` naming
/// `pid` as its owner.
fn tui_endpoint_with_owner(root: &str, socket: &str, instance: &str, pid: Value) -> String {
    let name = format!("{:x}", Sha256::digest(socket.as_bytes()))[..16].to_owned();
    let dir = write_endpoint(
        root,
        &name,
        &[(
            "endpoint.json",
            json!({ "layout": 2, "endpoint_kind": "tui", "socket": socket }),
        )],
    );
    fs::write(
        format!("{dir}/host.pid"),
        json!({ "instance_id": instance }).to_string(),
    )
    .expect("write outer host.pid");
    let generation = format!("{dir}/generations/{instance}");
    fs::create_dir_all(&generation).expect("create generation dir");
    fs::write(
        format!("{generation}/host.pid"),
        json!({ "instance_id": instance, "socket": socket, "pid": pid }).to_string(),
    )
    .expect("write generation host.pid");
    dir
}

#[test]
fn layout_marker_required() {
    let dir = tempdir().unwrap();
    let root = dir.path().to_str().unwrap().to_owned();
    fs::create_dir_all(format!("{root}/rpc-host-daemon")).unwrap();
    assert!(list_registry_endpoints(&root).is_empty());
    fs::write(
        format!("{root}/rpc-host-daemon/layout.json"),
        r#"{"layout":1}"#,
    )
    .unwrap();
    assert!(list_registry_endpoints(&root).is_empty());
}

#[test]
fn is_tui_control_socket_matches_lowercase_hex_only() {
    // upstream `TUI_SOCKET_NAME = /^t-[0-9a-f]{16}\.sock$/`
    assert!(is_tui_control_socket("/tmp/t-0123456789abcdef.sock"));
    assert!(!is_tui_control_socket("/tmp/t-0123456789ABCDEF.sock"));
    assert!(!is_tui_control_socket("/tmp/t-0123456789abcde.sock"));
    assert!(!is_tui_control_socket("/tmp/rpc.sock"));
}

#[test]
fn control_socket_secret_path_appends() {
    assert_eq!(
        control_socket_secret_path("/tmp/x.sock"),
        "/tmp/x.sock.secret"
    );
}

#[test]
fn list_registry_endpoints_records_kinds_identities_and_versions() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);

    // `socket_names_directory` hashes the socket, so each directory is named by its own hash.
    let tui = "/run/t-0123456789abcdef.sock".to_owned();
    let legacy = "/run/rpc.sock".to_owned();
    let shard = "/run/i-0123456789abcdef.sock".to_owned();

    write_endpoint(
        &root,
        "85bd7e46b9fb2cd8",
        &[(
            "endpoint.json",
            json!({
                "layout": 2,
                "registry_version": 1,
                "endpoint_kind": "tui",
                "socket": tui.clone(),
                "created_at": "2026-09-29T00:00:00.000Z",
            }),
        )],
    );
    write_endpoint(
        &root,
        "1010e032b9710667",
        &[(
            "endpoint.json",
            json!({ "layout": 2, "socket": legacy.clone() }),
        )],
    );
    write_endpoint(
        &root,
        "1f68fe26d1f3effd",
        &[("settings.json", json!({ "socket": shard.clone() }))],
    );

    let listed = list_registry_endpoints(&root);
    let found = by_socket(&listed);

    let tui_entry = found.get(&tui).expect("the tui endpoint");
    assert_eq!(tui_entry.endpoint_kind, EndpointKind::Tui);
    assert_eq!(tui_entry.identity, EndpointIdentitySource::Endpoint);
    assert_eq!(tui_entry.registry_version, Some(1));

    let legacy_entry = found.get(&legacy).expect("the legacy endpoint");
    assert_eq!(legacy_entry.endpoint_kind, EndpointKind::RpcHost);
    assert_eq!(legacy_entry.identity, EndpointIdentitySource::Endpoint);
    assert_eq!(legacy_entry.registry_version, None);

    let shard_entry = found.get(&shard).expect("the shard endpoint");
    assert_eq!(shard_entry.identity, EndpointIdentitySource::Settings);
    assert_eq!(shard_entry.endpoint_kind, EndpointKind::RpcHost);
}

#[test]
fn a_directory_naming_no_matching_socket_is_unknown() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    // A record whose socket does not hash to its directory names no endpoint.
    write_endpoint(
        &root,
        "ffffffffffffffff",
        &[("endpoint.json", json!({ "socket": "/x.sock" }))],
    );

    let listed = list_registry_endpoints(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].socket, None);
    assert_eq!(listed[0].identity, EndpointIdentitySource::Unknown);
}

#[test]
fn a_generation_settings_record_identifies_its_endpoint() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let shard = "/run/i-0123456789abcdef.sock".to_owned();
    let endpoint_dir = write_endpoint(&root, "1f68fe26d1f3effd", &[]);
    fs::create_dir_all(format!("{endpoint_dir}/generations/g-1")).unwrap();
    fs::write(
        format!("{endpoint_dir}/generations/g-1/settings.json"),
        json!({ "socket": shard.clone() }).to_string(),
    )
    .unwrap();

    let listed = list_registry_endpoints(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].socket.as_deref(), Some(shard.as_str()));
    assert_eq!(
        listed[0].identity,
        EndpointIdentitySource::GenerationSettings
    );
}

#[test]
fn claimed_session_paths_reads_only_named_session_files() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let endpoint_dir = write_endpoint(&root, "ffffffffffffffff", &[]);
    let claims = format!("{endpoint_dir}/reservations");
    fs::create_dir_all(&claims).unwrap();
    let write = |name: &str, body: &str| fs::write(format!("{claims}/{name}"), body).unwrap();
    write("b0000000000000000.json", r#"{"sessionPath":"/s/b.jsonl"}"#);
    write("a0000000000000000.json", r#"{"sessionPath":"/s/a.jsonl"}"#);
    write("c0000000000000000.json", r#"{"sessionPath":""}"#);
    write("d0000000000000000.json", r#"{"sessionPath":7}"#);
    write("e0000000000000000.json", r#"{}"#);
    write("f0000000000000000.json", "{ not json");
    write("notes.txt", r#"{"sessionPath":"/s/not-a-claim.jsonl"}"#);

    assert_eq!(
        claimed_session_paths(&endpoint_dir),
        ["/s/a.jsonl".to_owned(), "/s/b.jsonl".to_owned()]
    );
}

#[test]
fn claimed_session_paths_is_empty_without_a_reservations_directory() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let endpoint_dir = write_endpoint(&root, "ffffffffffffffff", &[]);
    assert!(claimed_session_paths(&endpoint_dir).is_empty());
}

#[cfg(unix)]
#[test]
fn a_tui_endpoint_with_missing_socket_and_dead_owner_is_retired() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/t-0123456789abcdef.sock";
    tui_endpoint_with_owner(&root, socket, "g1", json!(dead_pid()));

    assert!(list_registry_endpoints(&root).is_empty());
}

#[test]
fn a_tui_endpoint_with_live_owner_is_kept() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/t-0123456789abcdef.sock";
    tui_endpoint_with_owner(&root, socket, "g1", json!(std::process::id()));

    let listed = list_registry_endpoints(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].socket.as_deref(), Some(socket));
}

#[cfg(unix)]
#[test]
fn a_tui_endpoint_whose_socket_exists_is_kept() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket_path = dir.path().join("t-0123456789abcdef.sock");
    fs::write(&socket_path, "").unwrap();
    let socket = socket_path.to_str().unwrap();
    tui_endpoint_with_owner(&root, socket, "g1", json!(dead_pid()));

    let listed = list_registry_endpoints(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].socket.as_deref(), Some(socket));
}

#[cfg(unix)]
#[test]
fn a_tui_endpoint_with_mismatched_generation_owner_is_kept() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/t-0123456789abcdef.sock";
    let other_socket = "/run/t-ffffffffffffffff.sock";
    let endpoint_dir = tui_endpoint_with_owner(&root, socket, "g1", json!(dead_pid()));
    let owner_file = format!("{endpoint_dir}/generations/g1/host.pid");

    fs::write(
        &owner_file,
        json!({ "instance_id": "g2", "socket": socket, "pid": dead_pid() }).to_string(),
    )
    .unwrap();
    assert_eq!(list_registry_endpoints(&root).len(), 1);

    fs::write(
        &owner_file,
        json!({ "instance_id": "g1", "socket": other_socket, "pid": dead_pid() }).to_string(),
    )
    .unwrap();
    assert_eq!(list_registry_endpoints(&root).len(), 1);
}

#[cfg(unix)]
#[test]
fn an_rpc_host_entry_with_missing_socket_is_never_retired() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/rpc.sock";
    let name = format!("{:x}", Sha256::digest(socket.as_bytes()))[..16].to_owned();
    let endpoint_dir = write_endpoint(
        &root,
        &name,
        &[("endpoint.json", json!({ "layout": 2, "socket": socket }))],
    );
    fs::write(
        format!("{endpoint_dir}/host.pid"),
        json!({ "instance_id": "g1" }).to_string(),
    )
    .unwrap();
    let generation = format!("{endpoint_dir}/generations/g1");
    fs::create_dir_all(&generation).unwrap();
    fs::write(
        format!("{generation}/host.pid"),
        json!({ "instance_id": "g1", "socket": socket, "pid": dead_pid() }).to_string(),
    )
    .unwrap();

    let listed = list_registry_endpoints(&root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].endpoint_kind, EndpointKind::RpcHost);
    assert_eq!(listed[0].socket.as_deref(), Some(socket));
}

#[cfg(unix)]
#[test]
fn a_tui_endpoint_with_bad_pid_or_instance_is_kept() {
    for pid in [json!(0), json!(-1), json!(2_147_483_648i64)] {
        let dir = tempdir().unwrap();
        let root = registry_root(&dir);
        let socket = "/run/t-0123456789abcdef.sock";
        tui_endpoint_with_owner(&root, socket, "g1", pid);

        assert_eq!(list_registry_endpoints(&root).len(), 1);
    }
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/t-0123456789abcdef.sock";
    let bad_instance = "../x";
    tui_endpoint_with_owner(&root, socket, bad_instance, json!(dead_pid()));

    assert_eq!(list_registry_endpoints(&root).len(), 1);
}

#[cfg(windows)]
#[test]
fn a_tui_endpoint_with_missing_socket_is_kept_on_windows() {
    let dir = tempdir().unwrap();
    let root = registry_root(&dir);
    let socket = "/run/t-0123456789abcdef.sock";
    tui_endpoint_with_owner(&root, socket, "g1", json!(12345));

    assert_eq!(list_registry_endpoints(&root).len(), 1);
}
