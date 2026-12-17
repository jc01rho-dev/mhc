#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use comment_checker_core::{COMMENT_CHECKER_RELEASE_VERSION, COMMENT_CHECKER_VERSION_MARKER};
use maho_ext_api::ComponentLogger;
use maho_omo_comment_checker::constants::COMMENT_CHECKER_CACHE_DIR_NAME;
use maho_omo_comment_checker::downloader::{
    DownloadTimeouts, PINNED_ASSETS, PinnedAsset, download_archive_with_timeouts,
    download_senpi_comment_checker_binary, hex_digest,
};
use maho_omo_comment_checker::types::SenpiCommentCheckerDownloadOptions;
use std::time::Duration;
use tempfile::tempdir;

#[derive(Default)]
struct RecordingLogger {
    entries: Mutex<Vec<(String, String)>>,
}

impl ComponentLogger for RecordingLogger {
    fn info(&self, message: &str, _details: Option<&serde_json::Value>) {
        self.entries
            .lock()
            .expect("test assertion")
            .push(("info".to_string(), message.to_string()));
    }
    fn warn(&self, message: &str, _details: Option<&serde_json::Value>) {
        self.entries
            .lock()
            .expect("test assertion")
            .push(("warn".to_string(), message.to_string()));
    }
    fn error(&self, message: &str, _details: Option<&serde_json::Value>) {
        self.entries
            .lock()
            .expect("test assertion")
            .push(("error".to_string(), message.to_string()));
    }
}

async fn serve_archive(
    status: u16,
) -> (String, Arc<Mutex<usize>>, tokio::sync::oneshot::Sender<()>) {
    let (url, requests, tx, _archive, _digest) = serve_archive_with_bytes(status).await;
    (url, requests, tx)
}

async fn serve_archive_with_bytes(
    status: u16,
) -> (
    String,
    Arc<Mutex<usize>>,
    tokio::sync::oneshot::Sender<()>,
    Vec<u8>,
    String,
) {
    let stage = tempdir().expect("stage");
    let script = stage.path().join("comment-checker");
    fs::write(
        &script,
        "#!/bin/sh
echo fixture-checker
",
    )
    .expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

    let archive = stage.path().join("fixture.tar.gz");
    let status_tar = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .arg("-C")
        .arg(stage.path())
        .arg("comment-checker")
        .status()
        .expect("tar");
    assert!(status_tar.success());

    let bytes = fs::read(&archive).expect("read archive");
    let served = bytes.clone();
    let digest = hex_digest(&served);
    let requests = Arc::new(Mutex::new(0));
    let requests_clone = requests.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((mut socket, _)) = res else { break };
                    *requests_clone.lock().expect("test assertion") += 1;
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    if status == 200 {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            served.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&served).await;
                    } else {
                        let header = format!("HTTP/1.1 {status} Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        let _ = socket.write_all(header.as_bytes()).await;
                    }
                    let _ = socket.shutdown().await;
                }
            }
        }
    });

    (
        format!("http://127.0.0.1:{port}/asset.tar.gz"),
        requests,
        tx,
        bytes,
        digest,
    )
}

#[test]
fn downloader_cache_dir_name_is_oh_my_opencode() {
    assert_eq!(COMMENT_CHECKER_CACHE_DIR_NAME, "oh-my-opencode");
}

#[tokio::test]
async fn given_empty_cache_and_reachable_release_when_downloading_then_binary_lands_executable_and_archive_removed()
 {
    let temp = tempdir().expect("temp");
    let cache_dir = temp.path().join("bin");
    let logger = Arc::new(RecordingLogger::default());
    let (url, requests, _shutdown, _archive, digest) = serve_archive_with_bytes(200).await;

    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("linux".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(cache_dir.clone()),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        // The served archive is this test's own fixture, so it is pinned by its digest.
        pins: Some(vec![PinnedAsset {
            asset: "comment-checker_v0.8.0_linux_amd64.tar.gz".into(),
            sha256: digest.into(),
        }]),
    })
    .await;

    assert_eq!(binary_path, Some(cache_dir.join("comment-checker")));
    assert!(cache_dir.join("comment-checker").exists());
    let perms = fs::metadata(cache_dir.join("comment-checker"))
        .expect("test assertion")
        .permissions();
    assert_ne!(perms.mode() & 0o111, 0);

    let mut entries: Vec<String> = fs::read_dir(&cache_dir)
        .expect("test assertion")
        .map(|e| {
            e.expect("test assertion")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "comment-checker".to_string(),
            COMMENT_CHECKER_VERSION_MARKER.to_string()
        ]
    );
    assert_eq!(*requests.lock().expect("test assertion"), 1);
    let levels: Vec<String> = logger
        .entries
        .lock()
        .expect("test assertion")
        .iter()
        .map(|(l, _)| l.clone())
        .collect();
    assert_eq!(levels, vec!["info".to_string()]);
}

#[tokio::test]
async fn given_cached_binary_recorded_at_pinned_release_when_downloading_again_then_cache_answers_without_request()
 {
    let temp = tempdir().expect("temp");
    let cache_dir = temp.path().join("bin");
    fs::create_dir_all(&cache_dir).expect("test assertion");
    let bin = cache_dir.join("comment-checker");
    fs::write(
        &bin,
        "#!/bin/sh
",
    )
    .expect("test assertion");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("test assertion");
    fs::write(
        cache_dir.join(COMMENT_CHECKER_VERSION_MARKER),
        format!(
            "{COMMENT_CHECKER_RELEASE_VERSION}
"
        ),
    )
    .expect("test assertion");

    let logger = Arc::new(RecordingLogger::default());
    let (url, requests, _shutdown, _archive, _digest) = serve_archive_with_bytes(200).await;

    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("linux".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(cache_dir.clone()),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        pins: None,
    })
    .await;

    assert_eq!(binary_path, Some(bin));
    assert_eq!(*requests.lock().expect("test assertion"), 0);
    assert!(logger.entries.lock().expect("test assertion").is_empty());
}

#[tokio::test]
async fn given_release_endpoint_fails_when_downloading_then_returns_none_with_warning_and_no_partial_files()
 {
    let temp = tempdir().expect("temp");
    let cache_dir = temp.path().join("bin");
    let logger = Arc::new(RecordingLogger::default());
    let (url, _requests, _shutdown) = serve_archive(503).await;

    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("linux".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(cache_dir.clone()),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        pins: None,
    })
    .await;

    assert!(binary_path.is_none());
    let entries = logger.entries.lock().expect("test assertion").clone();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "info");
    assert_eq!(entries[1].0, "warn");
    assert!(entries[1].1.contains("download failed"));

    let remaining: Vec<_> = if cache_dir.exists() {
        fs::read_dir(&cache_dir).expect("test assertion").collect()
    } else {
        vec![]
    };
    assert!(remaining.is_empty());
}

#[tokio::test]
async fn given_unsupported_platform_when_downloading_then_returns_none_without_contacting_network()
{
    let temp = tempdir().expect("temp");
    let cache_dir = temp.path().join("bin");
    let logger = Arc::new(RecordingLogger::default());
    let (url, requests, _shutdown, _archive, _digest) = serve_archive_with_bytes(200).await;

    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("freebsd".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(cache_dir),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        pins: None,
    })
    .await;

    assert!(binary_path.is_none());
    assert_eq!(*requests.lock().expect("test assertion"), 0);
    let entries = logger.entries.lock().expect("test assertion").clone();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "warn");
}

#[tokio::test]
async fn given_an_archive_whose_digest_differs_from_the_pin_when_downloading_then_nothing_is_installed()
 {
    let temp = tempdir().expect("temp");
    let cache_dir = temp.path().join("bin");
    let logger = Arc::new(RecordingLogger::default());
    let (url, _requests, _shutdown) = serve_archive(200).await;

    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("linux".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(cache_dir.clone()),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        pins: Some(vec![PinnedAsset {
            asset: "comment-checker_v0.8.0_linux_amd64.tar.gz".into(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".into(),
        }]),
    })
    .await;

    assert!(binary_path.is_none());
    assert!(!cache_dir.join("comment-checker").exists());
    assert!(
        fs::read_dir(&cache_dir)
            .expect("read cache")
            .next()
            .is_none()
    );
    let entries = logger.entries.lock().expect("test assertion").clone();
    assert_eq!(entries.len(), 2);
    assert!(entries[1].1.contains("download failed"));
}

const ZERO_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const OVER_LIMIT: &[u8] = &[b'z'; 4096];
fn limits(idle_ms: u64, total_ms: u64, max_bytes: u64) -> DownloadTimeouts {
    DownloadTimeouts {
        connect: Duration::from_secs(2),
        idle: Duration::from_millis(idle_ms),
        total: Duration::from_millis(total_ms),
        max_bytes,
    }
}
async fn serve_raw(
    header: &'static str,
    body: &'static [u8],
    close: bool,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(body).await;
        if close {
            let _ = socket.shutdown().await;
        } else {
            std::future::pending::<()>().await;
        }
    });
    (format!("http://{address}/asset.tar.gz"), server)
}
async fn stalled_download(url: &str, idle_ms: u64, total_ms: u64) -> (bool, Duration) {
    let temp = tempdir().expect("temp");
    let destination = temp.path().join("asset.tar.gz");
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        download_archive_with_timeouts(
            url,
            &destination,
            ZERO_DIGEST,
            limits(idle_ms, total_ms, 1024),
        ),
    )
    .await
    .expect("the download must end on its own deadline");
    assert!(!destination.exists());
    assert!(
        fs::read_dir(temp.path())
            .expect("read temp")
            .next()
            .is_none()
    );
    (outcome.is_err(), started.elapsed())
}

#[tokio::test]
async fn stalled_headers_or_body_hit_the_idle_timeout() {
    for (header, body) in [
        ("", &b""[..]),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
            &b"partial"[..],
        ),
    ] {
        let (url, server) = serve_raw(header, body, false).await;
        let (failed, elapsed) = stalled_download(&url, 250, 5000).await;
        assert!(failed && elapsed < Duration::from_secs(4), "{elapsed:?}");
        server.abort();
    }
}

#[tokio::test]
async fn trickling_download_hits_the_total_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n")
            .await;
        while socket.write_all(b"x").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let (failed, elapsed) =
        stalled_download(&format!("http://{address}/asset.tar.gz"), 5000, 400).await;
    assert!(failed && elapsed < Duration::from_secs(4), "{elapsed:?}");
    server.abort();
}

#[tokio::test]
async fn oversized_download_keeps_nothing() {
    let (url, server) = serve_raw(
        "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
        OVER_LIMIT,
        true,
    )
    .await;
    let temp = tempdir().expect("temp");
    let destination = temp.path().join("asset.tar.gz");
    let outcome = download_archive_with_timeouts(
        &url,
        &destination,
        &hex_digest(OVER_LIMIT),
        limits(30_000, 180_000, 1024),
    )
    .await;
    assert!(outcome.is_err(), "{outcome:?}");
    assert!(!destination.exists());
    assert!(
        fs::read_dir(temp.path())
            .expect("read temp")
            .next()
            .is_none()
    );
    server.abort();
}

#[tokio::test]
async fn unpinned_asset_returns_none_without_a_request() {
    let temp = tempdir().unwrap();
    let logger = Arc::new(RecordingLogger::default());
    let (url, requests, _shutdown, _archive, _digest) = serve_archive_with_bytes(200).await;
    let binary_path = download_senpi_comment_checker_binary(&SenpiCommentCheckerDownloadOptions {
        logger: Some(logger.clone()),
        platform: Some("linux".to_string()),
        arch: Some("x64".to_string()),
        cache_dir: Some(temp.path().join("bin")),
        resolve_asset_url: Some(Arc::new(move |_| url.clone())),
        pins: Some(vec![]),
    })
    .await;
    assert!(binary_path.is_none());
    assert_eq!(*requests.lock().expect("test assertion"), 0);
    let entries = logger.entries.lock().expect("test assertion").clone();
    assert_eq!(
        entries.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
        ["info", "warn"]
    );
}

#[test]
fn the_pin_table_covers_every_release_asset() {
    let expected: Vec<String> = [
        ("darwin", "x64"),
        ("darwin", "arm64"),
        ("linux", "x64"),
        ("linux", "arm64"),
        ("win32", "x64"),
    ]
    .into_iter()
    .filter_map(|(platform, arch)| {
        comment_checker_core::resolve_comment_checker_release_asset(platform, arch, None)
            .map(|asset| asset.asset_name)
    })
    .collect();
    let pinned: Vec<&str> = PINNED_ASSETS.iter().map(|pin| pin.asset.as_ref()).collect();
    assert_eq!(pinned, expected);
    assert!(
        PINNED_ASSETS
            .iter()
            .all(|pin| pin.sha256.len() == 64 && pin.sha256.bytes().all(|b| b.is_ascii_hexdigit()))
    );
}

#[test]
fn hex_digest_is_the_lowercase_sha256() {
    assert_eq!(
        hex_digest(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
