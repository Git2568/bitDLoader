use std::{
    io::{Read, Write},
    net::TcpListener,
    num::NonZeroU64,
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use bitdloader_lib::{
    core::*,
    http::{download_http, DownloadFailure, DownloadOutcome},
    storage::TaskStore,
    task_manager::TaskManager,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn server(responses: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        for response in responses {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "No HTTP request arrived");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("HTTP fixture failed: {error}"),
                }
            };
            // Windows accepted sockets inherit the listener's nonblocking
            // state. The fixture below deliberately uses blocking I/O.
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                match socket.read(&mut buffer) {
                    Ok(0) => panic!("HTTP fixture received an incomplete request"),
                    Err(error) => panic!("HTTP fixture could not read request: {error}"),
                    Ok(count) => request.extend_from_slice(&buffer[..count]),
                }
                assert!(request.len() < 64 * 1024);
            }
            socket
                .write_all(&response)
                .expect("HTTP fixture could not send response");
        }
    });
    (format!("http://{address}/download.bin"), handle)
}

fn response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn specification(url: String, directory: &Path) -> TaskSpec {
    TaskSpec {
        target: SaveTarget {
            directory: directory.to_path_buf(),
            name: None,
        },
        options: TaskOptions {
            proxy: ProxyChoice::Direct,
            ..Default::default()
        },
        protocol: ProtocolSpec::Http {
            url,
            options: HttpOptions {
                max_retries: Some(0),
                ..Default::default()
            },
        },
        checksum: None,
    }
}

async fn download(
    spec: &TaskSpec,
    token: &CancellationToken,
) -> Result<DownloadOutcome, DownloadFailure> {
    let (sender, mut receiver) = mpsc::channel(8);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let result = download_http(spec, &TaskId::new("integration"), token, &sender).await;
    drop(sender);
    drain.await.unwrap();
    result
}

#[tokio::test]
async fn verifies_md5_and_sha256_of_downloaded_files() {
    for (algorithm, expected) in [
        (ChecksumAlgorithm::Md5, "900150983cd24fb0d6963f7d28e17f72"),
        (
            ChecksumAlgorithm::Sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
    ] {
        let (url, server) = server(vec![response("200 OK", b"abc")]);
        let directory = tempfile::tempdir().unwrap();
        let mut spec = specification(url, directory.path());
        spec.checksum = Some(ChecksumSpec {
            algorithm,
            expected: expected.to_uppercase(),
        });
        let done = download(&spec, &CancellationToken::new()).await.unwrap();
        assert_eq!(
            std::fs::read(directory.path().join(done.file_name)).unwrap(),
            b"abc"
        );
        assert_eq!(done.completed_bytes, 3);
        server.join().unwrap();
    }
}

#[tokio::test]
async fn supports_chunked_responses_without_known_size() {
    let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec();
    let (url, server) = server(vec![bytes]);
    let directory = tempfile::tempdir().unwrap();
    let done = download(
        &specification(url, directory.path()),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(done.total_bytes, None);
    assert_eq!(done.completed_bytes, 5);
    assert_eq!(
        std::fs::read(directory.path().join(done.file_name)).unwrap(),
        b"abcde"
    );
    server.join().unwrap();
}

#[tokio::test]
async fn checksum_mismatch_never_creates_a_final_file() {
    let (url, server) = server(vec![response("200 OK", b"abc")]);
    let directory = tempfile::tempdir().unwrap();
    let mut spec = specification(url, directory.path());
    spec.checksum = Some(ChecksumSpec {
        algorithm: ChecksumAlgorithm::Sha256,
        expected: "0".repeat(64),
    });
    let failure = download(&spec, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        DownloadFailure::Error(TaskError {
            code: TaskErrorCode::Integrity,
            stage: TaskErrorStage::Verifying,
            ..
        })
    ));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    server.join().unwrap();
}

#[tokio::test]
async fn rejects_partial_and_not_found_responses() {
    for status in ["206 Partial Content", "404 Not Found"] {
        let (url, server) = server(vec![response(status, b"abc")]);
        let directory = tempfile::tempdir().unwrap();
        let failure = download(
            &specification(url, directory.path()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            failure,
            DownloadFailure::Error(TaskError {
                code: TaskErrorCode::Protocol,
                ..
            })
        ));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        server.join().unwrap();
    }
}

#[tokio::test]
async fn rejects_truncated_downloads() {
    let (url, server) = server(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nabc".to_vec(),
    ]);
    let directory = tempfile::tempdir().unwrap();
    assert!(download(
        &specification(url, directory.path()),
        &CancellationToken::new()
    )
    .await
    .is_err());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    server.join().unwrap();
}

#[tokio::test]
async fn retries_server_errors_without_appending_old_data() {
    let (url, server) = server(vec![
        response("503 Service Unavailable", b"busy"),
        response("200 OK", b"abc"),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let mut spec = specification(url, directory.path());
    if let ProtocolSpec::Http { options, .. } = &mut spec.protocol {
        options.max_retries = Some(1);
    }
    let done = download(&spec, &CancellationToken::new()).await.unwrap();
    assert_eq!(
        std::fs::read(directory.path().join(done.file_name)).unwrap(),
        b"abc"
    );
    server.join().unwrap();
}

#[tokio::test]
async fn cancellation_interrupts_throttling_and_removes_partial_files() {
    let (url, server) = server(vec![response("200 OK", &vec![42; 64 * 1024])]);
    let directory = tempfile::tempdir().unwrap();
    let mut spec = specification(url, directory.path());
    spec.options.download_limit = RateLimit::BytesPerSecond(NonZeroU64::new(1024).unwrap());
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let cancel_job = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        signal.cancel();
    });
    let result = tokio::time::timeout(Duration::from_secs(3), download(&spec, &cancel))
        .await
        .unwrap();
    assert!(matches!(result, Err(DownloadFailure::Cancelled)));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    cancel_job.await.unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn manager_creates_persists_and_pages_a_completed_download() {
    let (url, server) = server(vec![response("200 OK", b"abc")]);
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("new-downloads");
    let store = Arc::new(TaskStore::new(directory.path().join("cache")).unwrap());
    let manager = Arc::new(TaskManager::new(store.clone(), Arc::new(|_| {})).unwrap());
    let created = manager
        .create(CreateTaskRequest {
            spec: specification(url, &destination),
        })
        .unwrap();
    assert_eq!(created.status, TaskStatus::Queued);
    let deadline = Instant::now() + Duration::from_secs(10);
    let done = loop {
        let page = manager.list(0, 20).unwrap();
        assert_eq!(page.total, 1);
        let task = &page.items[0];
        if matches!(task.status, TaskStatus::Completed | TaskStatus::Failed) {
            break task.clone();
        }
        assert!(Instant::now() < deadline, "Download did not terminate");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
    assert!(done.revision > created.revision);
    assert_eq!(
        std::fs::read(destination.join(done.spec.target.name.as_ref().unwrap())).unwrap(),
        b"abc"
    );
    assert_eq!(store.load_task(&done.id).unwrap(), done);
    let reloaded = TaskStore::new(directory.path().join("cache")).unwrap();
    reloaded.recover_interrupted().unwrap();
    assert_eq!(
        reloaded.list_tasks(0, 20).unwrap().items[0].status,
        TaskStatus::Completed
    );
    manager.delete(done.id.as_str()).unwrap();
    assert_eq!(store.list_tasks(0, 20).unwrap().total, 0);
    assert!(destination.join(done.spec.target.name.unwrap()).exists());
    server.join().unwrap();
}
