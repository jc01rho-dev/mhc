#![cfg(any(unix, windows))]
#[cfg(unix)]
use maho_rpc::rpc_client::ClientFrame;
use maho_rpc::rpc_client::RpcSocketClient;
#[cfg(unix)]
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
#[tokio::test]
async fn authenticated_client_sends_secret_before_correlated_protocol_request() {
    use tokio::io::AsyncBufReadExt;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("authenticated.sock");
    let secret_path = temp.path().join("secret");
    let secret = maho_rpc::socket_transport::create_socket_secret(&secret_path).unwrap();
    #[cfg(unix)]
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    #[cfg(windows)]
    let listener = {
        let address = maho_rpc::socket_transport::resolve_socket_transport_address(
            path.to_str().unwrap(),
            "win32",
            Some(&secret),
        )
        .unwrap();
        maho_rpc::host_lifecycle::win32_pipe::create_first_instance(&address).unwrap()
    };
    let (finish, finished) = tokio::sync::oneshot::channel();
    let host = async {
        #[cfg(unix)]
        let (mut stream, _) = listener.accept().await.unwrap();
        #[cfg(windows)]
        let mut stream = {
            listener.connect().await.unwrap();
            listener
        };
        maho_rpc::socket_transport::authenticate_socket(&mut stream, &secret)
            .await
            .unwrap();
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = tokio::io::BufReader::new(read).lines();
        let command: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["type"], "get_protocol_info");
        write
            .write_all(
                maho_rpc::jsonl::serialize_json_line(
                    &serde_json::json!({"id":command["id"],"type":"response","success":true}),
                )
                .unwrap()
                .as_bytes(),
            )
            .await
            .unwrap();
        finished.await.unwrap();
    };
    let client = async {
        let mut client = RpcSocketClient::connect_authenticated(&path, &secret_path)
            .await
            .unwrap();
        assert_eq!(
            client
                .request(
                    serde_json::json!({"type":"get_protocol_info"}),
                    false,
                    |_| {},
                    |_| {}
                )
                .await
                .unwrap()["success"],
            true
        );
        finish.send(()).unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(client, host)
    })
    .await
    .unwrap();
}

/// A pipe that serves an endpoint's name without its secret is never joined, whether the client finds no secret
/// or another one.
#[cfg(windows)]
#[tokio::test]
async fn a_pipe_whose_secret_is_missing_or_different_is_not_joined() {
    use maho_rpc::{
        host_lifecycle::win32_pipe, rpc_client::connect_windows_pipe, socket_transport,
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("unproven.sock");
    let endpoint = path.to_str().unwrap();
    let address =
        socket_transport::resolve_socket_transport_address(endpoint, "win32", None).unwrap();
    let _unproven = win32_pipe::create_first_instance(&address).unwrap();
    let missing = connect_windows_pipe(&path, None).await.unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let secret_path = socket_transport::socket_secret_path(endpoint).unwrap();
    socket_transport::create_socket_secret(std::path::Path::new(&secret_path)).unwrap();
    let different = connect_windows_pipe(&path, None).await.unwrap_err();
    assert_eq!(different.kind(), std::io::ErrorKind::NotFound);
}

#[cfg(unix)]
#[tokio::test]
async fn refused_open_discards_prelease_events_and_preserves_current_lease() {
    let (client, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(client);
    client.frames.session_id = Some("existing".into());
    let serve = async {
        let mut request = vec![0; "{\"type\":\"open_session\",\"id\":\"req_1\"}\n".len()];
        host.read_exact(&mut request).await.unwrap();
        host.write_all(b"{\"type\":\"agent_start\",\"sessionId\":\"refused\"}\n{\"type\":\"response\",\"id\":\"req_1\",\"success\":false,\"error\":\"denied\"}\n").await.unwrap();
    };
    let open = client.open_session(serde_json::json!({}), |_| {
        panic!("refused lease must not replay")
    });
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(open, serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap_err().to_string(), "denied");
    assert!(!client.frames.pending_open_session);
    assert_eq!(client.frames.session_id.as_deref(), Some("existing"));
    assert!(client.frames.flush_pending_session_events().is_empty());
}
#[cfg(unix)]
#[tokio::test]
async fn failed_socket_write_retires_request_debt() {
    let (client, host) = tokio::net::UnixStream::pair().unwrap();
    drop(host);
    let mut client = RpcSocketClient::from_stream(client);
    assert!(
        client
            .send(serde_json::json!({"type":"get_state"}), false, true)
            .await
            .is_err()
    );
    assert!(client.frames.reject_pending().is_empty());
}
#[cfg(unix)]
#[tokio::test]
async fn opening_replays_only_selected_lease_then_routes_next_command() {
    let (client, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(client);
    let serve = async {
        let mut request = vec![0; "{\"type\":\"open_session\",\"id\":\"req_1\"}\n".len()];
        host.read_exact(&mut request).await.unwrap();
        host.write_all(b"{\"type\":\"agent_start\",\"sessionId\":\"other\"}\n{\"type\":\"agent_start\",\"sessionId\":\"selected\"}\n{\"type\":\"response\",\"id\":\"req_1\",\"success\":true,\"data\":{\"sessionId\":\"selected\",\"state\":{}}}\n").await.unwrap();
    };
    let mut events = vec![];
    let open = client.open_session(serde_json::json!({}), |event| events.push(event));
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(open, serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap()["sessionId"], "selected");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["sessionId"], "selected");
    assert_eq!(
        client
            .send(serde_json::json!({"type":"get_state"}), true, true)
            .await
            .unwrap()["sessionId"],
        "selected"
    );
}
#[cfg(unix)]
#[tokio::test]
async fn response_hook_runs_before_next_frame_from_same_socket_read() {
    let (client, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(client);
    let seen = std::cell::Cell::new(false);
    let serve = async {
        let mut request = vec![0; "{\"type\":\"get_state\",\"id\":\"req_1\"}\n".len()];
        host.read_exact(&mut request).await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
        assert_eq!(request["id"], "req_1");
        host.write_all(b"{\"type\":\"response\",\"id\":\"req_1\",\"success\":true}\n{\"type\":\"agent_start\"}\n").await.unwrap();
    };
    let request = client.request(
        serde_json::json!({"type":"get_state"}),
        false,
        |_| panic!("following event overtook response"),
        |_| seen.set(true),
    );
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(request, serve)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(seen.get());
    assert!(matches!(
        client.receive().await.unwrap(),
        Some(ClientFrame::Event(_))
    ));
}
#[cfg(unix)]
#[tokio::test]
async fn real_socket_correlates_response_before_following_event() {
    let (client, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(client);
    client.frames.session_id = Some("lease".into());
    let command = client
        .send(serde_json::json!({"type":"get_messages"}), true, true)
        .await
        .unwrap();
    let mut bytes = vec![0; command.to_string().len() + 1];
    host.read_exact(&mut bytes).await.unwrap();
    let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(request["sessionId"], "lease");
    host.write_all(b"{\"type\":\"response\",\"id\":\"req_1\",\"success\":true}\n{\"type\":\"agent_start\",\"sessionId\":\"lease\"}\n").await.unwrap();
    assert!(matches!(
        client.receive().await.unwrap(),
        Some(ClientFrame::Response(_))
    ));
    assert!(matches!(
        client.receive().await.unwrap(),
        Some(ClientFrame::Event(_))
    ));
    host.shutdown().await.unwrap();
    assert!(client.receive().await.unwrap().is_none());
    assert!(client.frames.reject_pending().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn waiting_for_a_request_preserves_an_earlier_reply() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (socket, host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(socket);
    let first = client
        .send(serde_json::json!({"type":"get_messages"}), false, true)
        .await
        .unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let serve = async {
        let (read, mut write) = host.into_split();
        let mut lines = BufReader::new(read).lines();
        let earlier: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let current: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        for request in [earlier, current] {
            let response = serde_json::json!({"type":"response","id":request["id"],"success":true});
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        finished.await.unwrap();
    };
    let call = async {
        let response = client
            .request(
                serde_json::json!({"type":"get_state"}),
                false,
                |_| {},
                |_| {},
            )
            .await
            .unwrap();
        assert_ne!(response["id"], first["id"]);
        match client.receive().await.unwrap() {
            Some(ClientFrame::Response(response)) => assert_eq!(response["id"], first["id"]),
            other => panic!("expected the queued response, got {other:?}"),
        }
        finish.send(()).unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(call, serve)
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn collecting_events_preserves_an_unrelated_reply() {
    let (socket, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(socket);
    let request = client
        .send(serde_json::json!({"type":"get_state"}), false, true)
        .await
        .unwrap();
    let response = serde_json::json!({"type":"response","id":request["id"],"success":true});
    host.write_all(format!("{response}\n{{\"type\":\"agent_settled\"}}\n").as_bytes())
        .await
        .unwrap();
    let events = client
        .collect_events(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "agent_settled");
    match client.receive().await.unwrap() {
        Some(ClientFrame::Response(response)) => assert_eq!(response["id"], request["id"]),
        other => panic!("expected the queued response, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn cancelling_a_partial_socket_write_retires_the_connection() {
    let (socket, mut host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(socket);
    let payload = "x".repeat(8 * 1024 * 1024);
    let mut first = [0];
    {
        let send = client.send(
            serde_json::json!({"type":"set_session_name","name":payload}),
            false,
            true,
        );
        tokio::pin!(send);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                result = &mut send => panic!("frame unexpectedly completed: {result:?}"),
                result = host.read_exact(&mut first) => { result.unwrap(); }
            }
        })
        .await
        .unwrap();
    }
    let mut bytes = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        host.read_to_end(&mut bytes),
    )
    .await
    .expect("the incomplete frame must close the transport")
    .unwrap();
    assert_ne!(first[0], b'\n');
    assert!(!bytes.contains(&b'\n'));
    assert!(client.frames.reject_pending().is_empty());
    assert!(
        client
            .send(serde_json::json!({"type":"get_state"}), false, true)
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_sent_socket_open_retires_the_connection() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (socket, host) = tokio::net::UnixStream::pair().unwrap();
    let mut client = RpcSocketClient::from_stream(socket);
    client.frames.session_id = Some("existing".into());
    let (sent, seen) = tokio::sync::oneshot::channel();
    let serve = async {
        let mut lines = BufReader::new(host).lines();
        let request: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(request["type"], "open_session");
        sent.send(()).unwrap();
        assert!(lines.next_line().await.unwrap().is_none());
    };
    let call = async {
        {
            let open = client.open_session(serde_json::json!({}), |_| {});
            tokio::pin!(open);
            tokio::select! {
                result = &mut open => panic!("open unexpectedly completed: {result:?}"),
                result = seen => result.unwrap(),
            }
        }
        assert!(!client.frames.pending_open_session);
        assert!(client.frames.session_id.is_none());
        assert!(client.frames.reject_pending().is_empty());
        assert!(
            client
                .send(serde_json::json!({"type":"get_state"}), false, true)
                .await
                .is_err()
        );
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(serve, call)
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn public_client_start_authenticates_before_sending_commands() {
    use maho_rpc::{
        rpc_client::{RpcClient, RpcClientOptions},
        rpc_public_auth::public_rpc_stream,
        rpc_public_key::RpcPublicEndpoint,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("public.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let endpoint = Arc::new(RpcPublicEndpoint::new(temp.path(), path.to_str().unwrap()).unwrap());
    endpoint.publish().unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let host = async {
        let (stream, _) = listener.accept().await.unwrap();
        let stream = public_rpc_stream(stream, endpoint, true);
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        let probe: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(probe["type"], "get_protocol_info");
        let response = serde_json::json!({
            "type":"response", "command":"get_protocol_info", "id":probe["id"],
            "success":true, "data":{"capabilities":[]}
        });
        write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        let command: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["type"], "get_state");
        let response = serde_json::json!({
            "type":"response", "id":command["id"], "success":true,
            "data":{"isStreaming":false}
        });
        write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        finished.await.unwrap();
    };
    let call = async {
        let client = RpcClient::new(RpcClientOptions {
            socket_path: Some(path),
            agent_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        });
        client.start().await.unwrap();
        assert_eq!(client.get_state().await.unwrap()["isStreaming"], false);
        finish.send(()).unwrap();
        client.stop().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn host_session_list_reaches_an_enforcing_public_endpoint() {
    use maho_rpc::{
        host_probe::with_rpc_key_root,
        host_runner::HostTarget,
        host_session_runner::{HostSessionAction, HostSessionRequest, run_host_session_request},
        rpc_public_auth::public_rpc_stream,
        rpc_public_key::RpcPublicEndpoint,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let endpoint = Arc::new(RpcPublicEndpoint::new(temp.path(), path.to_str().unwrap()).unwrap());
    endpoint.publish().unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let host = async {
        let (stream, _) = listener.accept().await.unwrap();
        let stream = public_rpc_stream(stream, endpoint, true);
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        for expected in ["get_protocol_info", "list_sessions", "get_protocol_info"] {
            let command: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(command["type"], expected);
            let data = if expected == "list_sessions" {
                serde_json::json!({"sessions":[]})
            } else {
                serde_json::json!({"capabilities":[]})
            };
            let response = serde_json::json!({
                "type":"response", "command":expected, "id":command["id"],
                "success":true, "data":data
            });
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        finished.await.unwrap();
    };
    let call = async {
        let request = HostSessionRequest {
            target: HostTarget {
                socket: path.to_str().unwrap().to_owned(),
                agent_dir: temp.path().to_path_buf(),
            },
            action: HostSessionAction::List,
        };
        let outcome =
            with_rpc_key_root(temp.path().to_path_buf(), run_host_session_request(request)).await;
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.payload["sessions"], serde_json::json!([]));
        finish.send(()).unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_utf8_socket_paths_keep_the_existing_direct_connection() {
    use maho_rpc::rpc_client::{RpcClient, RpcClientOptions};
    use std::os::unix::ffi::OsStringExt;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let path = temp
        .path()
        .join(std::ffi::OsString::from_vec(b"rpc-\xff.sock".to_vec()));
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let host = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let command: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["type"], "get_state");
        let response = serde_json::json!({
            "type":"response", "id":command["id"], "success":true,
            "data":{"isStreaming":false}
        });
        write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        finished.await.unwrap();
    };
    let call = async {
        let client = RpcClient::new(RpcClientOptions {
            socket_path: Some(path),
            ..Default::default()
        });
        client.start().await.unwrap();
        assert_eq!(client.get_state().await.unwrap()["isStreaming"], false);
        finish.send(()).unwrap();
        client.stop().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn high_level_start_authenticates_a_windows_pipe() {
    use maho_rpc::{
        host_lifecycle::win32_pipe,
        rpc_client::{RpcClient, RpcClientOptions},
        socket_transport,
    };
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    let endpoint = path.to_str().unwrap();
    let secret_path = socket_transport::socket_secret_path(endpoint).unwrap();
    let secret =
        socket_transport::create_socket_secret(std::path::Path::new(&secret_path)).unwrap();
    let address =
        socket_transport::resolve_socket_transport_address(endpoint, "win32", Some(&secret))
            .unwrap();
    let listener = win32_pipe::create_first_instance(&address).unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let host = async {
        listener.connect().await.unwrap();
        let mut pipe = listener;
        socket_transport::authenticate_socket(&mut pipe, &secret)
            .await
            .unwrap();
        let mut pipe = BufReader::new(pipe);
        let mut line = String::new();
        pipe.read_line(&mut line).await.unwrap();
        let command: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(command["type"], "get_state");
        let response = serde_json::json!({
            "type":"response", "id":command["id"], "success":true,
            "data":{"isStreaming":false}
        });
        pipe.get_mut()
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        finished.await.unwrap();
    };
    let call = async {
        let client = RpcClient::new(RpcClientOptions {
            socket_path: Some(path),
            ..Default::default()
        });
        client.start().await.unwrap();
        assert_eq!(client.get_state().await.unwrap()["isStreaming"], false);
        finish.send(()).unwrap();
        client.stop().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn incorrect_windows_pipe_secret_is_rejected_before_rpc() {
    use maho_rpc::{host_lifecycle::win32_pipe, socket_transport};

    let temp = tempfile::tempdir().unwrap();
    let logical = temp.path().join("host.sock");
    let correct = [7_u8; socket_transport::SOCKET_SECRET_BYTES];
    let address = socket_transport::resolve_socket_transport_address(
        logical.to_str().unwrap(),
        "win32",
        Some(&correct),
    )
    .unwrap();
    let wrong_path = temp.path().join("wrong.secret");
    std::fs::write(&wrong_path, [9_u8; socket_transport::SOCKET_SECRET_BYTES]).unwrap();
    let listener = win32_pipe::create_first_instance(&address).unwrap();
    let host = async {
        listener.connect().await.unwrap();
        let mut pipe = listener;
        socket_transport::authenticate_socket(&mut pipe, &correct)
            .await
            .unwrap_err()
            .kind()
    };
    let call = async {
        let mut client =
            RpcSocketClient::connect_authenticated(std::path::Path::new(&address), &wrong_path)
                .await
                .unwrap();
        client
            .request(
                serde_json::json!({"type":"get_state"}),
                false,
                |_| {},
                |_| {},
            )
            .await
    };
    let (refusal, response) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
    assert_eq!(refusal, std::io::ErrorKind::PermissionDenied);
    assert!(response.is_err());
}

#[cfg(windows)]
#[tokio::test]
async fn cancelling_a_sent_open_closes_the_windows_pipe() {
    use maho_rpc::{host_lifecycle::win32_pipe, rpc_client::RpcClient, socket_transport};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cancel-open.sock");
    let endpoint = path.to_str().unwrap();
    let secret_path = socket_transport::socket_secret_path(endpoint).unwrap();
    let secret =
        socket_transport::create_socket_secret(std::path::Path::new(&secret_path)).unwrap();
    let address =
        socket_transport::resolve_socket_transport_address(endpoint, "win32", Some(&secret))
            .unwrap();
    let listener = win32_pipe::create_first_instance(&address).unwrap();
    let (sent, seen) = tokio::sync::oneshot::channel();
    let host = async {
        listener.connect().await.unwrap();
        let mut pipe = listener;
        socket_transport::authenticate_socket(&mut pipe, &secret)
            .await
            .unwrap();
        let mut lines = BufReader::new(pipe).lines();
        let frame: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(frame["type"], "open_session");
        sent.send(()).unwrap();
        assert!(lines.next_line().await.unwrap().is_none());
    };
    let call = async {
        let client = RpcClient::connect(&path).await.unwrap();
        {
            let open = client.open_session(serde_json::json!({}));
            tokio::pin!(open);
            tokio::select! {
                result = &mut open => panic!("open unexpectedly completed: {result:?}"),
                result = seen => result.unwrap(),
            }
        }
        assert!(client.get_state().await.is_err());
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(host, call)
    })
    .await
    .unwrap();
}

#[cfg(windows)]
async fn exercise_stalled_windows_frame(stop: bool) {
    use maho_rpc::{rpc_client::RpcClient, socket_transport};
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;

    let temp = tempfile::tempdir().expect("temporary directory");
    let path = temp.path().join("partial-write.sock");
    let endpoint = path.to_str().expect("UTF-8 socket path");
    let secret_path = socket_transport::socket_secret_path(endpoint).expect("secret path");
    let secret = socket_transport::create_socket_secret(std::path::Path::new(&secret_path))
        .expect("create secret");
    let address =
        socket_transport::resolve_socket_transport_address(endpoint, "win32", Some(&secret))
            .expect("resolve pipe address");
    let listener = ServerOptions::new()
        .first_pipe_instance(true)
        .in_buffer_size(1)
        .create(&address)
        .expect("create pipe");
    let (sent, seen) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let host = async {
        listener.connect().await.expect("connect pipe");
        let mut pipe = listener;
        socket_transport::authenticate_socket(&mut pipe, &secret)
            .await
            .expect("authenticate pipe");
        let mut first = [0];
        pipe.read_exact(&mut first).await.expect("read first byte");
        sent.send(()).expect("signal the first byte");
        released.await.expect("wait for cancellation");
        let mut bytes = Vec::new();
        match pipe.read_to_end(&mut bytes).await {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                ) => {}
            Err(error) => panic!("pipe read failed: {error}"),
        }
        assert_ne!(first[0], b'\n');
        assert!(!bytes.contains(&b'\n'));
    };
    let call = async {
        let client = RpcClient::connect(&path).await.expect("connect client");
        let payload = "x".repeat(8 * 1024 * 1024);
        {
            let send = client.set_session_name(&payload);
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => panic!("frame unexpectedly completed: {result:?}"),
                result = seen => result.expect("observe the first byte"),
            }
            if stop {
                let (result, ()) = tokio::join!(&mut send, client.stop());
                assert!(result.is_err());
            }
        }
        release.send(()).expect("release pipe reader");
        assert!(client.get_state().await.is_err());
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(host, call)
    })
    .await
    .expect("partial frame scenario must finish");
}

#[cfg(windows)]
#[tokio::test]
async fn cancelling_a_partial_windows_frame_closes_the_pipe() {
    exercise_stalled_windows_frame(false).await;
}

#[cfg(windows)]
#[tokio::test]
async fn stop_wakes_a_windows_writer_blocked_on_pipe_capacity() {
    exercise_stalled_windows_frame(true).await;
}
