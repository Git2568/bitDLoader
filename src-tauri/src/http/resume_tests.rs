use super::*;
use crate::core::{CreateTaskRequest, TaskSnapshot};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
};

#[derive(Clone, Copy)]
enum ServerMode {
    Complete,
    Changed,
    IgnoreRange,
    DisconnectOnce,
    SlowFirst,
    RequireReferer,
    RedirectWithReferer,
    NotFound,
}

/// Loopback-only fixture: reads a whole request, bounds all waits, and treats a
/// client stopping a response as an expected disconnect rather than a panic.
fn server(body: Vec<u8>, mode: ServerMode) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let thread = thread::spawn(move || {
        let count = if matches!(
            mode,
            ServerMode::DisconnectOnce | ServerMode::SlowFirst | ServerMode::RedirectWithReferer
        ) {
            2
        } else {
            1
        };
        let mut requests = Vec::new();
        for index in 0..count {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream: TcpStream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("loopback fixture accept failed: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).unwrap();
                assert!(n > 0 && request.len() < 65536);
                request.extend_from_slice(&buffer[..n]);
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            if matches!(mode, ServerMode::NotFound)
                || (matches!(
                    mode,
                    ServerMode::RequireReferer | ServerMode::RedirectWithReferer
                ) && !request
                    .lines()
                    .any(|line| line == "referer: https://source.example/watch"))
            {
                requests.push(request);
                let status = if matches!(mode, ServerMode::NotFound) {
                    "404 Not Found"
                } else {
                    "403 Forbidden"
                };
                // Error-page encoding must not hide the real access refusal.
                let _ = stream.write_all(format!("HTTP/1.1 {status}\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
                continue;
            }
            if index == 0 && matches!(mode, ServerMode::RedirectWithReferer) {
                requests.push(request);
                let _ = stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            let offset = request.lines().find_map(|line| {
                line.strip_prefix("range: bytes=")
                    .and_then(|v| v.strip_suffix('-'))
                    .and_then(|v| v.parse::<usize>().ok())
            });
            requests.push(request);
            let start = if matches!(mode, ServerMode::IgnoreRange) {
                0
            } else {
                offset.unwrap_or(0)
            };
            let status = if offset.is_some() && !matches!(mode, ServerMode::IgnoreRange) {
                "206 Partial Content"
            } else {
                "200 OK"
            };
            let etag = if matches!(mode, ServerMode::Changed) {
                "version-b"
            } else {
                "version-a"
            };
            let range = if status.starts_with("206") {
                format!(
                    "Content-Range: bytes {start}-{}/{}\r\n",
                    body.len() - 1,
                    body.len()
                )
            } else {
                String::new()
            };
            let headers = format!("HTTP/1.1 {status}\r\nETag: \"{etag}\"\r\nContent-Length: {}\r\n{range}Connection: close\r\n\r\n", body.len() - start);
            if stream.write_all(headers.as_bytes()).is_err() {
                continue;
            }
            if index == 0 && matches!(mode, ServerMode::DisconnectOnce) {
                let end = (start + 100).min(body.len());
                let _ = stream.write_all(&body[start..end]);
            } else {
                for chunk in body[start..].chunks(32 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    if index == 0 && matches!(mode, ServerMode::SlowFirst) {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        requests
    });
    (url, thread)
}

fn fixture(root: &Path, url: &str) -> (Arc<TaskStore>, TaskSpec, TaskId) {
    let directory = root.join("downloads");
    std::fs::create_dir_all(&directory).unwrap();
    let request: CreateTaskRequest = serde_json::from_value(serde_json::json!({
        "spec": { "target": { "directory": directory, "name": "payload.bin" },
            "options": { "proxy": { "type": "direct" } },
            "protocol": { "type": "http", "url": url, "options": { "maxRetries": 1 } } }
    }))
    .unwrap();
    let id = TaskId::new("resume-test");
    let store = Arc::new(TaskStore::new(root.join("data")).unwrap());
    store
        .save_task(&TaskSnapshot::new(id.clone(), request.spec.clone()))
        .unwrap();
    (store, request.spec, id)
}

fn seed(store: &TaskStore, spec: &TaskSpec, id: &TaskId, body: &[u8], total: u64) -> Checkpoint {
    let temp = tempfile::Builder::new()
        .prefix(".bitdloader-resume-test-")
        .suffix(".part")
        .tempfile_in(&spec.target.directory)
        .unwrap();
    temp.as_file().write_all(body).unwrap();
    temp.as_file().sync_all().unwrap();
    store
        .artifacts()
        .record_temporary(id, temp.path(), temp.as_file())
        .unwrap();
    let identity = file_identity(temp.as_file()).unwrap();
    let part_path = std::fs::canonicalize(temp.path()).unwrap();
    let _ = temp.keep().unwrap();
    let ProtocolSpec::Http { url, .. } = &spec.protocol else {
        unreachable!()
    };
    let checkpoint = Checkpoint {
        version: 1,
        task_id: id.clone(),
        generation: "test-generation".into(),
        sequence: 1,
        part_path,
        identity,
        request_fingerprint: fingerprint(spec),
        final_url_fingerprint: hash(url),
        file_name: "payload.bin".into(),
        etag: Some("\"version-a\"".into()),
        total_bytes: Some(total),
        durable_bytes: body.len() as u64,
        prefix_sha256: hash(body),
        data_complete: false,
        output_path: None,
    };
    store.save_resume(&checkpoint).unwrap();
    checkpoint
}

async fn run_download(
    store: Arc<TaskStore>,
    spec: &TaskSpec,
    id: &TaskId,
) -> Result<DownloadOutcome, DownloadFailure> {
    let (sender, _receiver) = tokio::sync::mpsc::channel(128);
    tokio::time::timeout(
        Duration::from_secs(15),
        download(
            spec,
            id,
            &CancellationToken::new(),
            &sender,
            Arc::new(DiagnosticRecorder::new(id.clone(), spec)),
            store,
            GlobalProxySettings::default(),
        ),
    )
    .await
    .expect("download timed out")
}

#[tokio::test]
async fn manual_proxy_routes_each_task_and_can_keep_a_valid_prefix() {
    for choice in ["inherit", "custom", "direct"] {
        let body = vec![53u8; 1000];
        let (endpoint, proxy_server) = server(body.clone(), ServerMode::Complete);
        let root = tempfile::tempdir().unwrap();
        let origin = if choice == "direct" {
            endpoint.as_str()
        } else {
            "http://origin.invalid/file"
        };
        let (store, mut spec, id) = fixture(root.path(), origin);
        let old_fingerprint = fingerprint(&spec);
        if choice == "custom" {
            // Changing only the proxy must not discard a validated checkpoint.
            seed(&store, &spec, &id, &body[..400], 1000);
        }
        let address = endpoint.trim_end_matches("/file");
        spec.options.proxy = match choice {
            "inherit" => ProxyChoice::Inherit,
            "custom" => ProxyChoice::Custom(address.trim_start_matches("http://").into()),
            _ => ProxyChoice::Direct,
        };
        assert_eq!(old_fingerprint, fingerprint(&spec));
        let global = GlobalProxySettings {
            mode: GlobalProxyMode::Custom,
            address: if choice == "inherit" {
                address.into()
            } else {
                "http://127.0.0.1:9".into()
            },
        };
        let recorder = Arc::new(DiagnosticRecorder::new(id.clone(), &spec));
        let (sender, _receiver) = tokio::sync::mpsc::channel(128);
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            download(
                &spec,
                &id,
                &CancellationToken::new(),
                &sender,
                recorder.clone(),
                store,
                global,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            std::fs::read(spec.target.directory.join(result.file_name)).unwrap(),
            body
        );
        let requests = proxy_server.join().unwrap();
        assert_eq!(requests.len(), 1);
        let mode = if choice == "direct" {
            assert!(requests[0].starts_with("get /file http/1.1"));
            "direct"
        } else {
            assert!(requests[0].starts_with("get http://origin.invalid/file http/1.1"));
            if choice == "custom" {
                assert!(requests[0].contains("range: bytes=400-"));
                "task_custom"
            } else {
                "global_custom"
            }
        };
        let report = recorder.snapshot();
        assert_eq!(report.proxy_mode, mode);
        let expected_status = if choice == "custom" { 206 } else { 200 };
        assert!(report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase
                == crate::diagnostics::RequestPhase::ServerResponse
                && request.http_status == Some(expected_status))));
        assert!(report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase
                == crate::diagnostics::RequestPhase::ResponseBody
                && request.outcome == crate::diagnostics::RequestOutcome::Completed)));
    }
}

#[tokio::test]
async fn forbidden_response_explains_source_and_preserves_existing_prefix() {
    for (source, resume) in [
        (None, false),
        (None, true),
        (Some("https://source.example/watch"), false),
        (Some("https://wrong.example/"), true),
    ] {
        let body = vec![37u8; 1000];
        let (url, server) = server(body.clone(), ServerMode::RequireReferer);
        let root = tempfile::tempdir().unwrap();
        let (store, mut spec, id) = fixture(root.path(), &url);
        if let (Some(value), ProtocolSpec::Http { options, .. }) = (source, &mut spec.protocol) {
            options.headers.push(crate::core::HttpHeader {
                name: "rEfErEr".into(),
                value: value.into(),
            });
        }
        let checkpoint = resume.then(|| seed(&store, &spec, &id, &body[..400], 1000));
        let result = run_download(store.clone(), &spec, &id).await;
        if source == Some("https://source.example/watch") {
            let outcome = result.unwrap();
            assert_eq!(
                std::fs::read(spec.target.directory.join(outcome.file_name)).unwrap(),
                body
            );
        } else {
            let Err(DownloadFailure::Error(error)) = result else {
                panic!("an access refusal must remain an HTTP error")
            };
            assert_eq!(error.code, TaskErrorCode::HttpForbidden);
            assert_eq!(error.stage, TaskErrorStage::Connecting);
            assert!(!error.retryable);
            assert!(error.detail.as_deref().unwrap().contains("来源网页"));
            assert!(error.detail.as_deref().unwrap().contains("Cloudflare"));
            assert!(error.message.contains(if source.is_some() {
                "已设置来源网页"
            } else {
                "可能缺少来源网页（Referer）"
            }));
            if let Some(checkpoint) = checkpoint {
                assert_eq!(std::fs::read(&checkpoint.part_path).unwrap(), body[..400]);
                assert_eq!(store.load_resume(&id).unwrap().unwrap().durable_bytes, 400);
            } else {
                assert!(store.load_resume(&id).unwrap().is_none());
                assert_eq!(
                    std::fs::read_dir(&spec.target.directory).unwrap().count(),
                    0
                );
            }
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].contains("referer:"), source.is_some());
    }
}

#[tokio::test]
async fn redirects_preserve_the_explicit_source_page() {
    let body = vec![42u8; 1000];
    let (url, server) = server(body.clone(), ServerMode::RedirectWithReferer);
    let root = tempfile::tempdir().unwrap();
    let (store, mut spec, id) = fixture(root.path(), &url);
    if let ProtocolSpec::Http { options, .. } = &mut spec.protocol {
        options.headers.push(crate::core::HttpHeader {
            name: "Referer".into(),
            value: "https://source.example/watch".into(),
        });
    }
    let outcome = run_download(store, &spec, &id).await.unwrap();
    assert_eq!(
        std::fs::read(spec.target.directory.join(outcome.file_name)).unwrap(),
        body
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request
        .lines()
        .any(|line| line == "referer: https://source.example/watch")));
}

#[tokio::test]
async fn other_http_errors_are_not_reported_as_corrupt_checkpoints() {
    let (url, server) = server(vec![0; 1000], ServerMode::NotFound);
    let root = tempfile::tempdir().unwrap();
    let (store, spec, id) = fixture(root.path(), &url);
    let Err(DownloadFailure::Error(error)) = run_download(store, &spec, &id).await else {
        panic!("expected a protocol error")
    };
    assert_eq!(error.code, TaskErrorCode::Protocol);
    assert_eq!(error.stage, TaskErrorStage::Connecting);
    assert!(error.message.contains("404"));
    server.join().unwrap();
}

#[tokio::test]
async fn resumes_validated_prefix_and_commits_correct_file() {
    let body: Vec<u8> = (0..1000).map(|n| (n % 251) as u8).collect();
    let (url, server) = server(body.clone(), ServerMode::Complete);
    let root = tempfile::tempdir().unwrap();
    let (store, spec, id) = fixture(root.path(), &url);
    let checkpoint = seed(&store, &spec, &id, &body[..400], body.len() as u64);
    let outcome = run_download(store.clone(), &spec, &id).await.unwrap();
    assert_eq!(outcome.completed_bytes, body.len() as u64);
    assert_eq!(
        std::fs::read(spec.target.directory.join(outcome.file_name)).unwrap(),
        body
    );
    assert!(!checkpoint.part_path.exists());
    let requests = server.join().unwrap();
    assert!(requests[0].contains("range: bytes=400-"));
    assert!(requests[0].contains("if-range: \"version-a\""));
}

#[tokio::test]
async fn remote_change_and_ignored_range_never_append() {
    for mode in [ServerMode::Changed, ServerMode::IgnoreRange] {
        let body = vec![7u8; 1000];
        let (url, server) = server(body.clone(), mode);
        let root = tempfile::tempdir().unwrap();
        let (store, spec, id) = fixture(root.path(), &url);
        let checkpoint = seed(&store, &spec, &id, &body[..400], 1000);
        assert!(matches!(
            run_download(store.clone(), &spec, &id).await,
            Err(DownloadFailure::Error(TaskError {
                code: TaskErrorCode::Integrity,
                ..
            }))
        ));
        assert_eq!(std::fs::read(&checkpoint.part_path).unwrap(), body[..400]);
        assert_eq!(store.load_resume(&id).unwrap().unwrap().durable_bytes, 400);
        assert!(!spec.target.directory.join("payload.bin").exists());
        server.join().unwrap();
    }
}

#[tokio::test]
async fn disconnect_retries_from_saved_prefix() {
    let body: Vec<u8> = (0..1000).map(|n| (n % 251) as u8).collect();
    let (url, server) = server(body.clone(), ServerMode::DisconnectOnce);
    let root = tempfile::tempdir().unwrap();
    let (store, spec, id) = fixture(root.path(), &url);
    seed(&store, &spec, &id, &body[..400], 1000);
    let outcome = run_download(store.clone(), &spec, &id).await.unwrap();
    assert_eq!(
        std::fs::read(spec.target.directory.join(outcome.file_name)).unwrap(),
        body
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.contains("range: bytes=")));
}

#[tokio::test]
async fn pause_checkpoint_survives_store_reopen_and_can_continue() {
    let body = vec![37u8; 4 * 1024 * 1024];
    let (url, server) = server(body.clone(), ServerMode::SlowFirst);
    let root = tempfile::tempdir().unwrap();
    let (store, spec, id) = fixture(root.path(), &url);
    let cancel = CancellationToken::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
    let recorder = Arc::new(DiagnosticRecorder::new(id.clone(), &spec));
    let transfer = download(
        &spec,
        &id,
        &cancel,
        &sender,
        recorder,
        store.clone(),
        GlobalProxySettings::default(),
    );
    tokio::pin!(transfer);
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                result = &mut transfer => break result,
                Some(update) = receiver.recv() => if update.completed_bytes > 0 { cancel.cancel(); },
            }
        }
    }).await.unwrap();
    assert!(matches!(result, Err(DownloadFailure::Cancelled)));
    let checkpoint = store.load_resume(&id).unwrap().unwrap();
    assert!(checkpoint.durable_bytes > 0 && checkpoint.durable_bytes < body.len() as u64);
    assert_eq!(
        hash(std::fs::read(&checkpoint.part_path).unwrap()),
        checkpoint.prefix_sha256
    );
    let reopened = Arc::new(TaskStore::new(root.path().join("data")).unwrap());
    reopened.recover_interrupted().unwrap();
    let snapshot = reopened.load_task(&id).unwrap();
    assert_eq!(snapshot.status, TaskStatus::Paused);
    assert_eq!(snapshot.progress.completed_bytes, checkpoint.durable_bytes);
    let outcome = run_download(reopened, &spec, &id).await.unwrap();
    assert_eq!(
        std::fs::read(spec.target.directory.join(outcome.file_name)).unwrap(),
        body
    );
    assert!(
        server.join().unwrap()[1].contains(&format!("range: bytes={}-", checkpoint.durable_bytes))
    );
}

#[tokio::test]
async fn restore_discards_uncommitted_tail_and_detects_local_changes() {
    let root = tempfile::tempdir().unwrap();
    let (store, spec, id) = fixture(root.path(), "http://127.0.0.1:1/file");
    let checkpoint = seed(&store, &spec, &id, b"prefix", 100);
    OpenOptions::new()
        .append(true)
        .open(&checkpoint.part_path)
        .unwrap()
        .write_all(b"uncommitted")
        .unwrap();
    let (file, _) = restore(&checkpoint, &spec, &CancellationToken::new(), &store)
        .await
        .unwrap();
    assert_eq!(file.metadata().await.unwrap().len(), 6);
    drop(file);
    std::fs::write(&checkpoint.part_path, b"CHANGE").unwrap();
    assert!(matches!(
        restore(&checkpoint, &spec, &CancellationToken::new(), &store).await,
        Err(DownloadFailure::Error(TaskError {
            code: TaskErrorCode::Integrity,
            ..
        }))
    ));
}

#[test]
fn weak_validators_and_changed_request_disable_automatic_resume() {
    assert!(valid_etag("\"version-a\""));
    assert!(!valid_etag("W/\"version-a\""));
    let root = tempfile::tempdir().unwrap();
    let (store, mut spec, id) = fixture(root.path(), "http://127.0.0.1:1/file");
    let mut checkpoint = seed(&store, &spec, &id, b"prefix", 100);
    checkpoint.etag = None;
    assert!(!checkpoint.info(&spec).can_resume);
    checkpoint.etag = Some("\"version-a\"".into());
    if let ProtocolSpec::Http { url, .. } = &mut spec.protocol {
        url.push_str("?changed");
    }
    assert!(!checkpoint.info(&spec).can_resume);
}
