#![cfg(unix)]
//! senpi#8586, ported from `test/suite/regressions/8586-unresponsive-replacement-keeps-isolation.test.ts`
//! (senpi `d7465253bd`, then `1036fc243a`) and `test/suite/host-unresponsive-replacement-profile.test.ts`: replacing
//! an UNRESPONSIVE host inherits its isolation. The successor starts without discovery and with exactly the
//! extensions the dead generation loaded, never the replacing client's, because the dead host's recorded launch
//! profile says so; a generation that recorded no profile is refused rather than replaced on a guess.
//!
//! NATIVE-DIVERGENCE: the fork does not port senpi's `host-child-health.ts`, so a mhc supervisor never reports its
//! own child unresponsive (the upstream SIGSTOP has no counterpart that produces one). The case that needs that
//! supervisor side is therefore not ported; what the replacement does with the recorded isolation is driven at its
//! own boundary instead: the recorded profile decides the successor's argv, and a replacement that has no profile to
//! inherit starts nothing.

// The inner attribute follows the module docs, as rustc requires. Upstream's test harness unwraps
// freely and the workspace denies unwrap_used; the unwraps below are on values this fixture
// controls (its own temp dir, its own registration, the arguments its own script records).
#![allow(clippy::unwrap_used)]

use maho_rpc::host_daemon_paths::{
    HostDaemonPaths, create_daemon_directories, create_host_daemon_paths,
};
use maho_rpc::host_daemon_registration::{
    HostRegistration, read_host_registration, write_host_registration,
};
use maho_rpc::host_protocol_info::{HostProtocolInfo, parse_host_protocol_info};
use serde_json::json;

/// The `--extension` a replacing client names: it must never load into the isolated host's sessions.
const NAMED_EXTENSION: &str = "/named-recorder.ts";
const BOUND: std::time::Duration = std::time::Duration::from_secs(120);

/// The launch profile of a host child running `host_args` plus `no_extensions`, derived the way a host derives its
/// own (`host_launch_profile(host_child_argv(args), cwd)`), with the extensions resolved absolutely.
fn launch_profile(
    cwd: &str,
    host_args: &[String],
    extensions: &[String],
    no_extensions: bool,
) -> maho_rpc::host_protocol_info::RpcLaunchProfile {
    let argv: Vec<String> = maho_rpc::host_ensure::host_child_argv(host_args)
        .into_iter()
        .chain(
            extensions
                .iter()
                .flat_map(|path| ["--extension".to_owned(), path.clone()]),
        )
        .chain(no_extensions.then(|| "--no-extensions".to_owned()))
        .collect();
    maho_rpc::protocol_identity::host_launch_profile(&argv, cwd).expect("launch profile")
}

fn protocol_with(
    instance_id: &str,
    launch_profile: Option<maho_rpc::host_protocol_info::RpcLaunchProfile>,
) -> HostProtocolInfo {
    let mut protocol = parse_host_protocol_info(&json!({
        "protocolVersion": 1,
        "serverVersion": "test",
        "capabilities": ["generation_handoff"],
        "instanceId": instance_id,
        // A generation whose child stopped answering: it refuses new work and is replaced, never attached to.
        "lifecycle": "unresponsive",
    }))
    .expect("protocol info");
    protocol.launch_profile = launch_profile;
    protocol
}

/// Registers this process as the generation `instance_id` serving `socket`, so the ensure proves its owner.
fn register(paths: &HostDaemonPaths, socket: &str, instance_id: &str) {
    write_host_registration(
        paths,
        &HostRegistration {
            pid: std::process::id(),
            process_start_time: maho_rpc::host_reservations::read_process_start_time(
                std::process::id(),
            ),
            socket: socket.into(),
            instance_id: instance_id.into(),
            generation: 1.,
            launch_profile_id: "isolated".into(),
            build: None,
        },
    )
    .expect("registration");
}

/// The successor is started by the ensure through `HostLaunch { command, args }`: the args are the successor's
/// whole argv. This script records them, binds nothing, and exits, so the launch is observed without a second host.
fn recording_launch(dir: &std::path::Path) -> maho_rpc::host_launch::HostLaunch {
    let script = dir.join("record-args.sh");
    let recorded = dir.join("successor-args.txt");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
            recorded.display()
        ),
    )
    .expect("script");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
    maho_rpc::host_launch::HostLaunch {
        command: script,
        args: vec![],
    }
}

// senpi "a newer client %s replaces an unresponsive --no-extensions host, and its retained session loads
// nothing": not ported here, the supervisor side. It needs a real supervised host whose
// SIGSTOPped child the supervisor reports `lifecycle: "unresponsive"`, the `_test.engine`
// override, and TS recorder extensions discovered from the agent dir. The fork does not port
// senpi's `host-child-health.ts`, so a mhc supervisor never reports its own child unresponsive,
// and `_test` hooks are not ported (`host_ensure_types.rs`). What the case asserts about the
// replacement is covered by the two tests below: the successor's argv is built from the recorded
// isolation, never the replacing client's extension, and no successor is launched for a
// generation that recorded no profile.

/// The successor's argv is what the handoff launches: the isolation of the dead generation, never the client's.
#[tokio::test]
async fn the_successor_argv_carries_only_the_recorded_extensions_and_no_extensions() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let socket = root.join("host.sock").to_string_lossy().into_owned();
    let paths = create_host_daemon_paths(&socket, root);
    create_daemon_directories(&paths).expect("daemon dirs");
    let recorded_extension = root
        .join("agent-dir-recorder")
        .to_string_lossy()
        .into_owned();
    // The dead generation ran isolated with exactly this one extension recorded.
    let dead = protocol_with(
        "isolated",
        Some(launch_profile(
            &std::env::current_dir().unwrap().to_string_lossy(),
            &["--no-extensions".to_owned()],
            std::slice::from_ref(&recorded_extension),
            true,
        )),
    );
    // The replacing client names an extension of its own, and an already isolated flag: both must be dropped.
    let replacing_client_args = maho_rpc::host_ensure::ensure_supervisor_args(
        &socket,
        &root.to_string_lossy(),
        &[
            "--extension".to_owned(),
            NAMED_EXTENSION.to_owned(),
            "--no-extensions".to_owned(),
        ],
    );
    register(&paths, &socket, "isolated");
    let launch = recording_launch(root);
    let recorded_args = root.join("successor-args.txt");
    let handoff = maho_rpc::host_handoff::HandoffOptions {
        host_args: replacing_client_args.clone(),
        policy: None,
        env: Default::default(),
        expected_runtime_build_id: None,
        launch_profile_id: String::new(),
        readiness_ms: 200,
        launch: Some(launch),
        allow_downgrade: false,
    };
    // The handoff re-probes the endpoint before it launches anything: serve the dead generation's own protocol
    // answer so the preflight sees the unresponsive isolated host the caller named.
    let serve = serve_protocol(std::path::Path::new(&socket), &dead);
    let registered = read_host_registration(&paths).expect("read").expect("one");
    let replaced = tokio::time::timeout(
        BOUND,
        maho_rpc::host_ensure_handoff::replace_unresponsive_generation(
            &socket,
            root,
            handoff,
            &dead,
            Some(&registered),
        ),
    )
    .await
    .expect("the replacement settles");
    assert!(matches!(
        replaced,
        Ok(maho_rpc::host_ensure::EnsuredHost::Refused(
            "host_unresponsive"
        ))
    ));
    let args: Vec<String> = std::fs::read_to_string(&recorded_args)
        .expect("the successor was launched")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        !args.iter().any(|arg| arg == NAMED_EXTENSION),
        "the replacing client's extension never reaches the successor: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--extension", &recorded_extension]),
        "the recorded extension does: {args:?}"
    );
    assert_eq!(
        args.iter().filter(|arg| *arg == "--no-extensions").count(),
        1,
        "{args:?}"
    );
    // Everything else the client named is kept as it was.
    let mut expected: Vec<String> = replacing_client_args
        .into_iter()
        .filter(|arg| arg != "--extension" && arg != NAMED_EXTENSION && arg != "--no-extensions")
        .collect();
    expected.extend(["--extension".to_owned(), recorded_extension.clone()]);
    expected.push("--no-extensions".to_owned());
    // prepare_successor prefixes the bind/replacing argv; the client's and inherited flags follow it.
    assert_eq!(args[0], "--socket");
    assert_eq!(args[1], socket);
    assert_eq!(args[2], "--bind");
    assert_eq!(args[3], format!("{socket}.next-1"));
    assert_eq!(args[4], "--replace");
    assert_eq!(&args[6..], expected.as_slice());
    serve.abort();
}

/// Answers every probe on `socket` with the protocol `info` describes, so a handoff's preflight sees that host.
#[cfg(unix)]
fn serve_protocol(
    socket: &std::path::Path,
    info: &HostProtocolInfo,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let listener = tokio::net::UnixListener::bind(socket).expect("bind");
    let data = serde_json::json!({
        "protocolVersion": 1,
        "serverVersion": "test",
        "capabilities": ["generation_handoff"],
        "instanceId": info.instance_id.clone(),
        "lifecycle": "unresponsive",
        "launch_profile": info.launch_profile.clone(),
    });
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let data = data.clone();
            tokio::spawn(async move {
                let mut socket = tokio::io::BufReader::new(socket);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap_or(0) != 0 {
                    let request: serde_json::Value =
                        serde_json::from_str(&line).unwrap_or_default();
                    let answer = serde_json::json!({
                        "id": request["id"],
                        "type": "response",
                        "success": true,
                        "data": data,
                    });
                    if socket
                        .get_mut()
                        .write_all(format!("{answer}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                    line.clear();
                }
            });
        }
    })
}

/// A generation that recorded no launch profile is refused, and no successor is launched: the supervisor's loop
/// keeps running while nothing names a replacement, and the endpoint's registration is left as it was.
#[tokio::test]
async fn replacing_a_generation_that_recorded_no_launch_profile_launches_no_successor() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let socket = root.join("host.sock").to_string_lossy().into_owned();
    let paths = create_host_daemon_paths(&socket, root);
    create_daemon_directories(&paths).expect("daemon dirs");
    register(&paths, &socket, "dead");
    let launch = recording_launch(root);
    let recorded_args = root.join("successor-args.txt");
    let registered = read_host_registration(&paths).expect("read").expect("one");
    let replaced = tokio::time::timeout(
        BOUND,
        maho_rpc::host_ensure_handoff::replace_unresponsive_generation(
            &socket,
            root,
            maho_rpc::host_handoff::HandoffOptions {
                host_args: vec![],
                policy: None,
                env: Default::default(),
                expected_runtime_build_id: None,
                launch_profile_id: String::new(),
                readiness_ms: 200,
                launch: Some(launch),
                allow_downgrade: false,
            },
            &protocol_with("dead", None),
            Some(&registered),
        ),
    )
    .await
    .expect("the replacement settles")
    .expect("no io error");
    assert!(matches!(
        replaced,
        maho_rpc::host_ensure::EnsuredHost::Refused("launch_profile_unknown")
    ));
    assert!(
        !recorded_args.exists(),
        "a successor was launched for a generation with no recorded profile"
    );
}
