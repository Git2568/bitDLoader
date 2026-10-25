//! Single-connection, bounded-memory HTTP downloads.
//! Managed downloads additionally persist and validate resumable prefixes.

pub(crate) mod resume;

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use md5::Md5;
use percent_encoding::percent_decode_str;
use reqwest::{
    header::{
        HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_DISPOSITION,
        REFERER, SERVER,
    },
    Client, Response, StatusCode, Url,
};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc::Sender,
    time::{interval, sleep, sleep_until, Interval, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;

use crate::{
    core::{
        ChecksumAlgorithm, FileConflictPolicy, HttpOptions, ProtocolSpec, ProxyChoice, RateLimit,
        TaskError, TaskErrorCode, TaskErrorStage, TaskId, TaskSpec, TaskStatus,
    },
    diagnostics::{redact_error_urls, DiagnosticRecorder, DiagnosticStage, TimingKind},
    input::sanitize_filename,
    network_settings::{resolve_task_proxy, GlobalProxyMode, GlobalProxySettings},
};

const BUFFER_SIZE: usize = 64 * 1024;
const UPDATE_INTERVAL: Duration = Duration::from_millis(250);

/// The application supplies durable ownership records independently of HTTP.
/// Record an intended final path before the no-clobber filesystem commit.
pub trait DownloadFileTracker: Send + Sync {
    fn record_temporary(
        &self,
        id: &TaskId,
        path: &Path,
        file: &std::fs::File,
    ) -> Result<(), TaskError>;
    fn prepare_output(
        &self,
        id: &TaskId,
        path: &Path,
        file: &std::fs::File,
    ) -> Result<(), TaskError>;
    fn confirm_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError>;
    fn discard_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError>;
}

#[derive(Debug, Clone)]
pub struct DownloadUpdate {
    pub status: TaskStatus,
    pub total_bytes: Option<u64>,
    pub completed_bytes: u64,
    pub download_bytes_per_sec: u64,
    pub eta_seconds: Option<u64>,
    pub file_name: Option<String>,
    pub range_supported: Option<bool>,
    pub active_connections: u16,
}

#[derive(Debug)]
pub struct DownloadOutcome {
    pub file_name: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug)]
pub enum DownloadFailure {
    Cancelled,
    Error(TaskError),
}

/// Streams an HTTP(S) response to a private temporary file, optionally verifies
/// its checksum, then atomically claims an unused final filename.
pub async fn download_http(
    spec: &TaskSpec,
    id: &TaskId,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
) -> Result<DownloadOutcome, DownloadFailure> {
    let recorder = Arc::new(DiagnosticRecorder::new(id.clone(), spec));
    let result = download_http_with_diagnostics(spec, id, cancel, updates, recorder.clone()).await;
    match &result {
        Ok(_) => recorder.finish(TaskStatus::Completed, None),
        Err(DownloadFailure::Cancelled) => recorder.finish(TaskStatus::Cancelled, None),
        Err(DownloadFailure::Error(error)) => {
            recorder.finish(TaskStatus::Failed, Some(error.clone()))
        }
    }
    result
}

/// Uses the task manager's shared recorder so detail snapshots remain available
/// while an operation is waiting and after its download future has ended.
pub async fn download_http_with_diagnostics(
    spec: &TaskSpec,
    id: &TaskId,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: Arc<DiagnosticRecorder>,
) -> Result<DownloadOutcome, DownloadFailure> {
    download_http_tracked(
        spec,
        id,
        cancel,
        updates,
        recorder,
        None,
        GlobalProxySettings::default(),
    )
    .await
}

pub async fn download_http_tracked(
    spec: &TaskSpec,
    id: &TaskId,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: Arc<DiagnosticRecorder>,
    files: Option<Arc<dyn DownloadFileTracker>>,
    global_proxy: GlobalProxySettings,
) -> Result<DownloadOutcome, DownloadFailure> {
    recorder.stage(DiagnosticStage::Requesting, "正在准备 HTTP 请求");
    let (url, options) = match &spec.protocol {
        ProtocolSpec::Http { url, options } => (url, options),
        _ => {
            return Err(failure(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "HTTP 下载引擎只能处理 HTTP 或 HTTPS 任务",
                None,
                false,
            ));
        }
    };
    let url = Url::parse(url).map_err(|_| {
        failure(
            TaskErrorCode::InvalidInput,
            TaskErrorStage::Preparing,
            "下载地址不是合法的 HTTP 链接",
            None,
            false,
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(failure(
            TaskErrorCode::InvalidInput,
            TaskErrorStage::Preparing,
            "下载地址必须使用 HTTP 或 HTTPS",
            None,
            false,
        ));
    }

    let (client, proxy_mode) = build_client(spec, &global_proxy)?;
    recorder.set_proxy_mode(proxy_mode);
    let headers = build_headers(options)?;
    let max_retries = options.max_retries.unwrap_or(2);
    let mut attempt = 0_u32;
    loop {
        recorder.begin_attempt(attempt.saturating_add(1));
        send_update(
            updates,
            cancel,
            DownloadUpdate {
                status: TaskStatus::Preparing,
                total_bytes: None,
                completed_bytes: 0,
                download_bytes_per_sec: 0,
                eta_seconds: None,
                file_name: spec.target.name.clone(),
                range_supported: None,
                active_connections: 0,
            },
        )
        .await?;

        let result = download_attempt(
            spec,
            id,
            &client,
            &url,
            &headers,
            cancel,
            updates,
            &recorder,
            files.as_deref(),
        )
        .await;
        if let Err(DownloadFailure::Error(error)) = &result {
            recorder.attempt_failed(error);
        }
        match result {
            Err(DownloadFailure::Error(error)) if error.retryable && attempt < max_retries => {
                // Every attempt owns and removes its own temporary file. Retries
                // never append bytes from potentially different remote versions.
                let backoff = Duration::from_millis(500 * (1_u64 << attempt.min(4)));
                attempt += 1;
                recorder.retry_wait(backoff);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                    _ = sleep(backoff) => {},
                }
            }
            result => return result,
        }
    }
}

fn build_client(
    spec: &TaskSpec,
    global_proxy: &GlobalProxySettings,
) -> Result<(Client, &'static str), DownloadFailure> {
    let effective_proxy =
        resolve_task_proxy(&spec.options.proxy, global_proxy).map_err(DownloadFailure::Error)?;
    let proxy_mode = match effective_proxy.mode {
        GlobalProxyMode::System => "system",
        GlobalProxyMode::Direct => "direct",
        GlobalProxyMode::Custom if matches!(spec.options.proxy, ProxyChoice::Custom(_)) => {
            "task_custom"
        }
        GlobalProxyMode::Custom => "global_custom",
    };
    let explicit_referer = matches!(
        &spec.protocol,
        ProtocolSpec::Http { options, .. }
            if options.headers.iter().any(|header| header.name.eq_ignore_ascii_case("referer"))
    );
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10))
        // Reqwest otherwise replaces an explicit source with the previous
        // download URL while following redirects.
        .referer(!explicit_referer)
        .user_agent("bitDLoader/0.1")
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd();
    match effective_proxy.mode {
        GlobalProxyMode::System => {}
        GlobalProxyMode::Direct => builder = builder.no_proxy(),
        GlobalProxyMode::Custom => {
            let proxy = reqwest::Proxy::all(&effective_proxy.address).map_err(|_| {
                failure(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "自定义代理地址无效",
                    None,
                    false,
                )
            })?;
            builder = builder.no_proxy().proxy(proxy);
        }
    }
    builder
        .build()
        .map(|client| (client, proxy_mode))
        .map_err(|error| request_failure(error, TaskErrorStage::Preparing))
}

fn build_headers(options: &HttpOptions) -> Result<HeaderMap, DownloadFailure> {
    let mut headers = HeaderMap::new();
    for header in &options.headers {
        let name = HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| {
            failure(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "自定义请求头名称不合法",
                None,
                false,
            )
        })?;
        if matches!(
            name.as_str(),
            "range"
                | "if-range"
                | "if-match"
                | "if-none-match"
                | "if-modified-since"
                | "if-unmodified-since"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "accept-encoding"
        ) {
            return Err(failure(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "该请求头由下载引擎管理，不能自定义",
                Some(name.to_string()),
                false,
            ));
        }
        let value = HeaderValue::from_str(&header.value).map_err(|_| {
            failure(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "自定义请求头的值不合法",
                Some(name.to_string()),
                false,
            )
        })?;
        headers.append(name, value);
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    Ok(headers)
}

async fn download_attempt(
    spec: &TaskSpec,
    id: &TaskId,
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: &Arc<DiagnosticRecorder>,
    files: Option<&dyn DownloadFileTracker>,
) -> Result<DownloadOutcome, DownloadFailure> {
    recorder.waiting_for_response();
    let request_timer = recorder.measure(TimingKind::Request);
    let mut response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
        response = client.get(url.clone()).headers(headers.clone()).send() => {
            response.map_err(|error| request_failure(error, TaskErrorStage::Connecting))?
        },
    };
    drop(request_timer);
    let status = response.status();
    recorder.response(status.as_u16(), response.url().scheme() == "https");
    if status != StatusCode::OK {
        return Err(response_failure(&response, headers));
    }

    recorder.stage(DiagnosticStage::Saving, "准备本地临时文件");
    let preparation_timer = recorder.measure(TimingKind::Save);
    let total_bytes = response.content_length();
    let range_supported = match response.headers().get(ACCEPT_RANGES) {
        Some(value) if value == "bytes" => Some(true),
        Some(value) if value == "none" => Some(false),
        _ => None,
    };
    let file_name = match &spec.target.name {
        Some(name) => {
            if name.is_empty() || sanitize_filename(name) != *name {
                return Err(failure(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "输出文件名必须是合法的单个文件名",
                    None,
                    false,
                ));
            }
            name.clone()
        }
        None => response_filename(&response),
    };
    if spec.options.file_conflict == FileConflictPolicy::Fail {
        match tokio::fs::symlink_metadata(spec.target.directory.join(&file_name)).await {
            Ok(_) => return Err(conflict_failure(&file_name)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage_failure(error, TaskErrorStage::Writing)),
        }
    }
    if cancel.is_cancelled() {
        return Err(DownloadFailure::Cancelled);
    }

    let safe_id: String = id
        .as_str()
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(64)
        .collect();
    tokio::fs::create_dir_all(&spec.target.directory)
        .await
        .map_err(|error| storage_failure(error, TaskErrorStage::Writing))?;
    if cancel.is_cancelled() {
        return Err(DownloadFailure::Cancelled);
    }
    let temp_file = tempfile::Builder::new()
        .prefix(&format!(".bitdloader-{safe_id}-"))
        .suffix(".part")
        .tempfile_in(&spec.target.directory)
        .map_err(|error| storage_failure(error, TaskErrorStage::Writing))?;
    if let Some(files) = files {
        files
            .record_temporary(id, temp_file.path(), temp_file.as_file())
            .map_err(DownloadFailure::Error)?;
    }
    let mut writer = File::from_std(
        temp_file
            .reopen()
            .map_err(|error| storage_failure(error, TaskErrorStage::Writing))?,
    );
    drop(preparation_timer);
    let mut progress = Progress::new(file_name.clone(), total_bytes, range_supported);
    recorder.stage(DiagnosticStage::Downloading, "开始接收响应体并写入临时文件");
    progress
        .emit(updates, cancel, TaskStatus::Downloading, 1)
        .await?;

    let transfer = transfer_body(
        &mut response,
        &mut writer,
        spec,
        &mut progress,
        cancel,
        updates,
        recorder,
        None,
    )
    .await;
    // Tokio filesystem writes finish on its blocking pool. Finish outstanding
    // writes and close the duplicate handle before NamedTempFile cleans up on
    // Windows, including when cancellation interrupted a network wait.
    if transfer.is_ok() {
        recorder.stage(DiagnosticStage::Saving, "传输结束，刷新并同步临时文件");
    }
    let save_timer = recorder.measure(TimingKind::Save);
    let flushed = writer.flush().await;
    let result = match transfer {
        Ok(()) => {
            flushed.map_err(|error| storage_failure(error, TaskErrorStage::Writing))?;
            writer
                .sync_all()
                .await
                .map_err(|error| storage_failure(error, TaskErrorStage::Writing))
        }
        Err(error) => Err(error),
    };
    drop(writer);
    drop(save_timer);
    result?;
    if cancel.is_cancelled() {
        return Err(DownloadFailure::Cancelled);
    }
    if let Some(total) = total_bytes {
        if progress.completed != total {
            return Err(failure(
                TaskErrorCode::Integrity,
                TaskErrorStage::Downloading,
                "下载长度与服务器声明的文件大小不一致",
                Some(format!("expected={total}; actual={}", progress.completed)),
                false,
            ));
        }
    }

    if let Some(checksum) = &spec.checksum {
        recorder.stage(DiagnosticStage::Verifying, "正在重新读取文件并验证完整性");
        progress
            .emit(updates, cancel, TaskStatus::Verifying, 0)
            .await?;
        let verify_timer = recorder.measure(TimingKind::Verify);
        let verified = verify_checksum(
            temp_file.path(),
            checksum.algorithm,
            &checksum.expected,
            cancel,
        )
        .await;
        drop(verify_timer);
        verified?;
    }
    if cancel.is_cancelled() {
        return Err(DownloadFailure::Cancelled);
    }

    // persist_noclobber claims the final path without a racy exists/rename pair.
    // Cancellation after this commit does not undo a successfully saved file.
    recorder.stage(DiagnosticStage::Saving, "正在提交最终下载文件");
    let save_timer = recorder.measure(TimingKind::Save);
    let persisted = persist_file(
        temp_file,
        &spec.target.directory,
        &file_name,
        spec.options.file_conflict,
        cancel,
        id,
        files,
    );
    drop(save_timer);
    let final_name = persisted?;
    Ok(DownloadOutcome {
        file_name: final_name,
        completed_bytes: progress.completed,
        total_bytes,
    })
}

async fn transfer_body(
    response: &mut Response,
    writer: &mut File,
    spec: &TaskSpec,
    progress: &mut Progress,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: &Arc<DiagnosticRecorder>,
    mut checkpoint: Option<&mut resume::Session>,
) -> Result<(), DownloadFailure> {
    let transfer_timer = recorder.measure(TimingKind::Transfer);
    let mut ticker = interval(UPDATE_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.tick().await;
    let rate = match spec.options.download_limit {
        RateLimit::BytesPerSecond(value) => Some(value.get()),
        _ => None,
    };
    let slice_size = rate
        .map(|value| ((value / 20).max(1)).min(BUFFER_SIZE as u64) as usize)
        .unwrap_or(BUFFER_SIZE);
    let rate_start = tokio::time::Instant::now();
    loop {
        // Preserve the pending network read across ticks, but do not attribute
        // checkpoint sync or progress publication time to network waiting.
        let mut read_timer = Some(recorder.measure(TimingKind::NetworkWait));
        let read = response.chunk();
        tokio::pin!(read);
        let chunk = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                _ = ticker.tick() => {
                    drop(read_timer.take());
                    if let Some(session) = checkpoint.as_deref_mut() {
                        if session.checkpoint_due(progress.completed) {
                            let _save_timer = recorder.measure(TimingKind::Save);
                            session.checkpoint(writer, progress.completed, false).await?;
                        }
                    }
                    recorder.sample(false);
                    progress.emit(updates, cancel, TaskStatus::Downloading, 1).await?;
                    read_timer = Some(recorder.measure(TimingKind::NetworkWait));
                },
                chunk = &mut read => {
                    break chunk.map_err(|error| request_failure(error, TaskErrorStage::Downloading))?;
                },
            }
        };
        drop(read_timer);
        let Some(chunk) = chunk else { break };
        recorder.received(chunk.len() as u64);
        for bytes in chunk.chunks(slice_size) {
            if let Some(rate) = rate {
                let expected_elapsed = Duration::from_secs_f64(
                    (progress.completed.saturating_sub(progress.initial_bytes) as f64
                        + bytes.len() as f64)
                        / rate as f64,
                );
                wait_for_rate(
                    rate_start + expected_elapsed,
                    &mut ticker,
                    progress,
                    updates,
                    cancel,
                    recorder,
                )
                .await?;
            }
            if cancel.is_cancelled() {
                return Err(DownloadFailure::Cancelled);
            }
            if progress.response_end.is_some_and(|end| {
                progress
                    .completed
                    .checked_add(bytes.len() as u64)
                    .is_none_or(|next| next > end)
            }) {
                return Err(failure(
                    TaskErrorCode::Integrity,
                    TaskErrorStage::Downloading,
                    "收到的数据超过服务器声明的响应区间",
                    None,
                    false,
                ));
            }
            let write_timer = recorder.measure(TimingKind::Write);
            let written = writer
                .write_all(bytes)
                .await
                .map_err(|error| storage_failure(error, TaskErrorStage::Writing));
            drop(write_timer);
            written?;
            progress.completed = progress
                .completed
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| {
                    failure(
                        TaskErrorCode::Integrity,
                        TaskErrorStage::Downloading,
                        "下载文件大小超出支持范围",
                        None,
                        false,
                    )
                })?;
            recorder.written(bytes.len() as u64);
            if let Some(session) = checkpoint.as_deref_mut() {
                session.written(bytes);
                if session.checkpoint_due(progress.completed) {
                    let _save_timer = recorder.measure(TimingKind::Save);
                    session
                        .checkpoint(writer, progress.completed, false)
                        .await?;
                }
            }
            if progress
                .total
                .is_some_and(|total| progress.completed > total)
            {
                return Err(failure(
                    TaskErrorCode::Integrity,
                    TaskErrorStage::Downloading,
                    "收到的数据超过服务器声明的文件大小",
                    None,
                    false,
                ));
            }
            if progress.last_emit.elapsed() >= UPDATE_INTERVAL {
                recorder.sample(false);
                progress
                    .emit(updates, cancel, TaskStatus::Downloading, 1)
                    .await?;
            }
        }
    }
    recorder.body_finished();
    recorder.sample(true);
    drop(transfer_timer);
    progress
        .emit(updates, cancel, TaskStatus::Downloading, 0)
        .await
}

async fn wait_for_rate(
    deadline: tokio::time::Instant,
    ticker: &mut Interval,
    progress: &mut Progress,
    updates: &Sender<DownloadUpdate>,
    cancel: &CancellationToken,
    recorder: &Arc<DiagnosticRecorder>,
) -> Result<(), DownloadFailure> {
    if deadline <= tokio::time::Instant::now() {
        return Ok(());
    }
    let _rate_timer = recorder.measure(TimingKind::RateLimit);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
            _ = ticker.tick() => {
                recorder.sample(false);
                progress.emit(updates, cancel, TaskStatus::Downloading, 1).await?;
            },
            _ = sleep_until(deadline) => return Ok(()),
        }
    }
}

struct Progress {
    filename: String,
    total: Option<u64>,
    completed: u64,
    initial_bytes: u64,
    response_end: Option<u64>,
    range_supported: Option<bool>,
    last_emit: Instant,
    last_bytes: u64,
    smoothed_speed: f64,
}

impl Progress {
    fn new(filename: String, total: Option<u64>, range_supported: Option<bool>) -> Self {
        Self {
            filename,
            total,
            completed: 0,
            initial_bytes: 0,
            response_end: total,
            range_supported,
            last_emit: Instant::now(),
            last_bytes: 0,
            smoothed_speed: 0.0,
        }
    }

    async fn emit(
        &mut self,
        updates: &Sender<DownloadUpdate>,
        cancel: &CancellationToken,
        status: TaskStatus,
        active_connections: u16,
    ) -> Result<(), DownloadFailure> {
        let now = Instant::now();
        let seconds = now.duration_since(self.last_emit).as_secs_f64();
        let delta = self.completed.saturating_sub(self.last_bytes);
        if delta == 0 || active_connections == 0 || status != TaskStatus::Downloading {
            self.smoothed_speed = 0.0;
        } else if seconds > 0.0 {
            let instant_speed = delta as f64 / seconds;
            self.smoothed_speed = if self.smoothed_speed == 0.0 {
                instant_speed
            } else {
                self.smoothed_speed * 0.5 + instant_speed * 0.5
            };
        }
        let speed = self.smoothed_speed as u64;
        let eta = self.total.and_then(|total| {
            (speed > 0).then(|| total.saturating_sub(self.completed).div_ceil(speed))
        });
        self.last_emit = now;
        self.last_bytes = self.completed;
        send_update(
            updates,
            cancel,
            DownloadUpdate {
                status,
                total_bytes: self.total,
                completed_bytes: self.completed,
                download_bytes_per_sec: speed,
                eta_seconds: eta,
                file_name: Some(self.filename.clone()),
                range_supported: self.range_supported,
                active_connections,
            },
        )
        .await
    }
}

async fn send_update(
    updates: &Sender<DownloadUpdate>,
    cancel: &CancellationToken,
    update: DownloadUpdate,
) -> Result<(), DownloadFailure> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(DownloadFailure::Cancelled),
        sent = updates.send(update) => sent.map_err(|_| failure(
            TaskErrorCode::Internal,
            TaskErrorStage::Downloading,
            "任务管理器已停止接收下载进度",
            None,
            false,
        )),
    }
}

async fn verify_checksum(
    path: &Path,
    algorithm: ChecksumAlgorithm,
    expected: &str,
    cancel: &CancellationToken,
) -> Result<(), DownloadFailure> {
    let mut file = File::open(path)
        .await
        .map_err(|error| storage_failure(error, TaskErrorStage::Verifying))?;
    let mut buffer = vec![0_u8; BUFFER_SIZE];
    let mut hasher = match algorithm {
        ChecksumAlgorithm::Md5 => ChecksumHasher::Md5(Md5::new()),
        ChecksumAlgorithm::Sha256 => ChecksumHasher::Sha256(Sha256::new()),
    };
    loop {
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        let count = file
            .read(&mut buffer)
            .await
            .map_err(|error| storage_failure(error, TaskErrorStage::Verifying))?;
        if count == 0 {
            break;
        }
        match &mut hasher {
            ChecksumHasher::Md5(hasher) => hasher.update(&buffer[..count]),
            ChecksumHasher::Sha256(hasher) => hasher.update(&buffer[..count]),
        }
    }
    let actual = match hasher {
        ChecksumHasher::Md5(hasher) => format!("{:x}", hasher.finalize()),
        ChecksumHasher::Sha256(hasher) => format!("{:x}", hasher.finalize()),
    };
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(failure(
            TaskErrorCode::Integrity,
            TaskErrorStage::Verifying,
            "文件完整性校验失败，文件未保存为最终下载结果",
            Some(format!("expected={expected}; actual={actual}")),
            false,
        ));
    }
    Ok(())
}

enum ChecksumHasher {
    Md5(Md5),
    Sha256(Sha256),
}

fn persist_file(
    mut temp: NamedTempFile,
    directory: &Path,
    original: &str,
    policy: FileConflictPolicy,
    cancel: &CancellationToken,
    id: &TaskId,
    files: Option<&dyn DownloadFileTracker>,
) -> Result<String, DownloadFailure> {
    for index in 0..10_000 {
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        let filename = if index == 0 {
            original.to_string()
        } else {
            numbered_filename(original, index)
        };
        let path = directory.join(&filename);
        if let Some(files) = files {
            files
                .prepare_output(id, &path, temp.as_file())
                .map_err(DownloadFailure::Error)?;
        }
        match temp.persist_noclobber(&path) {
            Ok(file) => {
                drop(file);
                if let Some(files) = files {
                    if let Err(error) = files.confirm_output(id, &path) {
                        // The pending claim is already durable. A metadata
                        // failure after commit must never trigger a re-download.
                        eprintln!("Unable to confirm saved file record: {}", error.message);
                    }
                }
                return Ok(filename);
            }
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                temp = error.file;
                if let Some(files) = files {
                    // This path was never claimed. Do not read or retain the
                    // unrelated conflicting file, which may be locked.
                    files
                        .discard_output(id, &path)
                        .map_err(DownloadFailure::Error)?;
                }
                if policy == FileConflictPolicy::Fail {
                    return Err(conflict_failure(original));
                }
            }
            Err(error) => return Err(storage_failure(error.error, TaskErrorStage::Writing)),
        }
    }
    Err(failure(
        TaskErrorCode::Storage,
        TaskErrorStage::Writing,
        "同名文件过多，请更换保存名称或目录",
        None,
        false,
    ))
}

fn numbered_filename(original: &str, index: u32) -> String {
    let path = PathBuf::from(original);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(extension)) => {
            format!(
                "{} ({index}).{}",
                stem.to_string_lossy(),
                extension.to_string_lossy()
            )
        }
        _ => format!("{original} ({index})"),
    }
}

fn response_filename(response: &Response) -> String {
    let suggested = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|header| header.to_str().ok())
        .and_then(disposition_filename)
        .or_else(|| {
            response
                .url()
                .path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|segment| !segment.is_empty())
                .map(|segment| percent_decode_str(segment).decode_utf8_lossy().into_owned())
        })
        .unwrap_or_else(|| "download.bin".into());
    sanitize_filename(&suggested)
}

fn disposition_filename(header: &str) -> Option<String> {
    let mut parameters = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in header.chars() {
        if character == ';' && !quoted {
            parameters.push(std::mem::take(&mut current));
            continue;
        }
        current.push(character);
        if escaped {
            escaped = false;
        } else if character == '\\' && quoted {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        }
    }
    parameters.push(current);
    let mut filename = None;
    for parameter in parameters.into_iter().skip(1) {
        let Some((key, value)) = parameter.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if key.trim().eq_ignore_ascii_case("filename*") {
            let value = value.trim_matches('"');
            let mut parts = value.splitn(3, '\'');
            if parts
                .next()
                .is_some_and(|encoding| encoding.eq_ignore_ascii_case("utf-8"))
            {
                let _language = parts.next();
                if let Some(encoded) = parts.next() {
                    if let Ok(decoded) = percent_decode_str(encoded).decode_utf8() {
                        if !decoded.trim().is_empty() {
                            return Some(decoded.into_owned());
                        }
                    }
                }
            }
        } else if key.trim().eq_ignore_ascii_case("filename") {
            let decoded = unquote_filename(value);
            if !decoded.trim().is_empty() {
                filename = Some(decoded);
            }
        }
    }
    filename
}

fn unquote_filename(value: &str) -> String {
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        let mut decoded = String::new();
        let mut escaped = false;
        for character in inner.chars() {
            if escaped {
                decoded.push(character);
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else {
                decoded.push(character);
            }
        }
        if escaped {
            decoded.push('\\');
        }
        decoded
    } else {
        value.to_string()
    }
}

fn request_failure(error: reqwest::Error, stage: TaskErrorStage) -> DownloadFailure {
    let timeout = error.is_timeout();
    let retryable = timeout || error.is_connect() || error.is_body() || error.is_request();
    // reqwest's Display deliberately contains only the outer request error.
    // Preserve the DNS/TCP/TLS causes for diagnostics after removing its URL;
    // request headers and the request object are never formatted here.
    let clean_error = error.without_url();
    let mut causes = vec![redact_error_urls(&clean_error.to_string())];
    let mut source = std::error::Error::source(&clean_error);
    for _ in 0..16 {
        let Some(cause) = source else { break };
        let message = redact_error_urls(&cause.to_string());
        if causes.last() != Some(&message) {
            causes.push(message);
        }
        source = cause.source();
    }
    failure(
        if timeout {
            TaskErrorCode::Timeout
        } else {
            TaskErrorCode::Network
        },
        stage,
        if timeout {
            "网络连接或读取超时"
        } else {
            "网络请求失败"
        },
        Some(causes.join(": ")),
        retryable,
    )
}

fn storage_failure(error: io::Error, stage: TaskErrorStage) -> DownloadFailure {
    failure(
        TaskErrorCode::Storage,
        stage,
        if stage == TaskErrorStage::Verifying {
            "无法读取下载文件进行校验"
        } else {
            "无法写入或保存下载文件"
        },
        Some(error.to_string()),
        false,
    )
}

fn conflict_failure(name: &str) -> DownloadFailure {
    failure(
        TaskErrorCode::Storage,
        TaskErrorStage::Writing,
        "保存目录中已存在同名文件",
        Some(name.to_string()),
        false,
    )
}

/// Diagnose access refusal before inspecting content encoding or resume ranges.
/// A 403 alone cannot prove which access rule was triggered.
fn response_failure(response: &Response, request_headers: &HeaderMap) -> DownloadFailure {
    let status = response.status();
    if status == StatusCode::FORBIDDEN {
        let has_referer = request_headers
            .get(REFERER)
            .is_some_and(|value| !value.as_bytes().is_empty());
        let message = if has_referer {
            "服务器拒绝访问（HTTP 403）；已设置来源网页，请检查来源、登录信息或链接是否过期"
        } else {
            "服务器拒绝访问（HTTP 403）；可能缺少来源网页（Referer），也可能需要登录或更新链接"
        };
        let mut detail = if has_referer {
            "任务已设置 Referer。请在任务选项的“高级 → 来源网页”中核对获取下载链接的网页地址；需要登录的资源还可能要求 Cookie 或 Authorization。"
        } else {
            "任务未配置来源网页（Referer）。请打开任务选项的“高级 → 来源网页”，填写获取下载链接的网页地址，保存后重新下载。也可在自定义请求头中填写 Referer: 网页地址。"
        }
        .to_string();
        if response
            .headers()
            .get(SERVER)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("cloudflare"))
        {
            detail.push_str("\n响应经过 Cloudflare；访问规则可能由站点安全策略控制。");
        }
        detail.push_str("\nHTTP 403 不能单独证明一定缺少来源，不会据此自动猜测来源或反复重试。");
        return failure(
            TaskErrorCode::HttpForbidden,
            TaskErrorStage::Connecting,
            message,
            Some(detail),
            false,
        );
    }
    failure(
        TaskErrorCode::Protocol,
        TaskErrorStage::Connecting,
        &format!("服务器返回 HTTP {}，未提供所需的下载响应", status.as_u16()),
        Some(format!("HTTP {status}")),
        status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error(),
    )
}

fn failure(
    code: TaskErrorCode,
    stage: TaskErrorStage,
    message: &str,
    detail: Option<String>,
    retryable: bool,
) -> DownloadFailure {
    DownloadFailure::Error(TaskError {
        code,
        stage,
        message: message.into(),
        detail,
        retryable,
    })
}

#[cfg(test)]
mod tests;
