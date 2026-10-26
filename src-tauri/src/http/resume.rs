//! Durable single-writer HTTP prefixes. Metadata is committed only after file sync.
use super::*;
use crate::{
    artifacts::{file_identity, FileIdentity},
    core::ResumeInfo,
    storage::TaskStore,
};
use reqwest::header::{
    CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE, RANGE,
};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io::SeekFrom, sync::Mutex};
use tokio::io::AsyncSeekExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Checkpoint {
    pub version: u32,
    pub task_id: TaskId,
    pub generation: String,
    pub sequence: u64,
    pub part_path: PathBuf,
    pub identity: FileIdentity,
    pub request_fingerprint: String,
    pub final_url_fingerprint: String,
    pub file_name: String,
    pub etag: Option<String>,
    pub total_bytes: Option<u64>,
    pub durable_bytes: u64,
    pub prefix_sha256: String,
    pub data_complete: bool,
    pub output_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<SegmentState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SegmentState {
    pub ranges: Vec<SegmentRange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SegmentRange {
    pub start: u64,
    pub end_exclusive: u64,
    pub durable_end: u64,
    pub sha256: String,
}

impl Checkpoint {
    /// Sum of durable ranges is progress, never a promise of a contiguous file.
    pub fn exportable_bytes(&self) -> u64 {
        let Some(state) = &self.segments else {
            return self.durable_bytes;
        };
        let mut prefix = 0;
        for range in &state.ranges {
            if range.start != prefix {
                break;
            }
            prefix = range.durable_end;
            if prefix != range.end_exclusive {
                break;
            }
        }
        prefix
    }

    pub fn info(&self, spec: &TaskSpec) -> ResumeInfo {
        let reason = if self.request_fingerprint != fingerprint(spec) {
            Some("链接、请求头或保存目录已变化，请重新下载".into())
        } else if self.durable_bytes > 0 && !self.data_complete && self.etag.is_none() {
            Some("服务器未提供强 ETag，无法安全续传，请重新下载".into())
        } else {
            None
        };
        ResumeInfo {
            durable_bytes: self.durable_bytes,
            exportable_bytes: Some(self.exportable_bytes()),
            can_resume: reason.is_none(),
            reason,
        }
    }
}

pub(crate) fn fingerprint(spec: &TaskSpec) -> String {
    let source = match &spec.protocol {
        ProtocolSpec::Http { url, options } => {
            serde_json::to_vec(&(url, &options.headers, &spec.target.directory))
        }
        _ => serde_json::to_vec(&spec.protocol),
    };
    hash(source.unwrap_or_default())
}

pub(super) fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

pub(super) fn resume_error(message: &str) -> DownloadFailure {
    failure(
        TaskErrorCode::Integrity,
        TaskErrorStage::Restoring,
        message,
        None,
        false,
    )
}

pub(super) fn strong_etag(response: &Response) -> Option<String> {
    response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| valid_etag(v))
        .map(str::to_owned)
}

fn valid_etag(value: &str) -> bool {
    value.len() >= 2
        && value.len() <= 4096
        && value.starts_with('"')
        && value.ends_with('"')
        && value.as_bytes()[1..value.len() - 1]
            .iter()
            .all(|b| *b == 0x21 || (0x23..=0x7e).contains(b))
}

pub(crate) struct Session {
    checkpoint: Checkpoint,
    hasher: Sha256,
    store: Arc<TaskStore>,
    saved_at: Instant,
}

impl Session {
    pub(super) fn written(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    pub(super) fn checkpoint_due(&self, completed: u64) -> bool {
        completed > self.checkpoint.durable_bytes
            && (self.saved_at.elapsed() >= Duration::from_secs(5)
                || completed.saturating_sub(self.checkpoint.durable_bytes) >= 8 * 1024 * 1024)
    }

    pub(super) async fn checkpoint(
        &mut self,
        writer: &mut File,
        completed: u64,
        complete: bool,
    ) -> Result<(), DownloadFailure> {
        writer
            .flush()
            .await
            .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
        writer
            .sync_all()
            .await
            .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
        let mut next = self.checkpoint.clone();
        next.sequence = next.sequence.saturating_add(1);
        next.durable_bytes = completed;
        next.prefix_sha256 = format!("{:x}", self.hasher.clone().finalize());
        next.data_complete = complete;
        if complete {
            next.total_bytes = Some(completed);
        }
        let store = self.store.clone();
        let saved = next.clone();
        tokio::task::spawn_blocking(move || store.save_resume(&saved))
            .await
            .map_err(|_| resume_error("保存断点的后台任务未能完成"))?
            .map_err(DownloadFailure::Error)?;
        self.checkpoint = next;
        self.saved_at = Instant::now();
        Ok(())
    }
}

/// No callbacks outlive this future. The manager keeps the task occupied until
/// it has joined all writes and metadata jobs, including on pause/cancel.
pub(crate) async fn download(
    spec: &TaskSpec,
    id: &TaskId,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: Arc<DiagnosticRecorder>,
    store: Arc<TaskStore>,
    global_proxy: GlobalProxySettings,
) -> Result<DownloadOutcome, DownloadFailure> {
    let ProtocolSpec::Http { url, options } = &spec.protocol else {
        return Err(resume_error("只有 HTTP/HTTPS 任务支持此下载引擎"));
    };
    let url = Url::parse(url).map_err(|_| resume_error("下载地址无效"))?;
    let (client, proxy_mode) = build_client(spec, &global_proxy)?;
    recorder.set_proxy_mode(proxy_mode);
    let headers = build_headers(options)?;
    let retries = options.max_retries.unwrap_or(2);
    for attempt in 0..=retries {
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        recorder.begin_attempt(attempt + 1);
        let previous = store.load_resume(id).map_err(DownloadFailure::Error)?;
        let result = if previous.as_ref().is_some_and(|cp| cp.segments.is_some() && !cp.data_complete) {
            super::segmented::attempt(spec, id, &client, &url, &headers, cancel,
                updates, &recorder, store.clone(), previous, None, attempt).await
        } else if previous.is_none() && options.max_connections.map(|value| value.get()) != Some(1) {
            match super::segmented::probe(&client, &url, &headers, cancel, &recorder, spec).await {
                Ok(super::segmented::ProbeResult::Supported(probe)) =>
                    super::segmented::attempt(spec, id, &client, &url, &headers, cancel,
                        updates, &recorder, store.clone(), None, Some(probe), attempt).await,
                Ok(super::segmented::ProbeResult::Single(response)) =>
                    attempt_download(spec, id, &client, &url, &headers, cancel, updates,
                        &recorder, store.clone(), response).await,
                Err(error) => Err(error),
            }
        } else {
            attempt_download(spec, id, &client, &url, &headers, cancel, updates,
                &recorder, store.clone(), None).await
        };
        match result {
            Err(DownloadFailure::Error(error)) if error.retryable && attempt < retries => {
                recorder.attempt_failed(&error);
                let backoff = Duration::from_millis(500 * (1_u64 << attempt.min(4)));
                recorder.retry_wait(backoff);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                    _ = sleep(backoff) => {},
                }
            }
            Err(DownloadFailure::Error(error)) => {
                recorder.attempt_failed(&error);
                return Err(DownloadFailure::Error(error));
            }
            other => return other,
        }
    }
    unreachable!("retry loop always returns on its last iteration")
}

pub(super) fn open_checked(
    path: &Path,
    identity: &FileIdentity,
    write: bool,
    _exclusive: bool,
) -> Result<std::fs::File, DownloadFailure> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(resume_error("恢复文件已被替换或不是普通文件，请重新下载"));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let sharing = if _exclusive {
            FILE_SHARE_READ
        } else {
            FILE_SHARE_READ | FILE_SHARE_DELETE | if write { 0 } else { FILE_SHARE_WRITE }
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(sharing);
    }
    let file = options
        .open(path)
        .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    if file_identity(&file).map_err(DownloadFailure::Error)? != *identity {
        return Err(resume_error("恢复文件标识不匹配，请重新下载"));
    }
    Ok(file)
}

pub(super) fn validate_checkpoint(checkpoint: &Checkpoint, spec: &TaskSpec) -> Result<(), DownloadFailure> {
    if checkpoint.version != 1
        || checkpoint.request_fingerprint != fingerprint(spec)
        || sanitize_filename(&checkpoint.file_name) != checkpoint.file_name
        || checkpoint
            .total_bytes
            .is_some_and(|total| checkpoint.durable_bytes > total)
        || (checkpoint.data_complete && checkpoint.total_bytes != Some(checkpoint.durable_bytes))
        || checkpoint.etag.as_deref().is_some_and(|v| !valid_etag(v))
    {
        return Err(resume_error("断点与当前任务不匹配，请重新下载"));
    }
    if let Some(state) = &checkpoint.segments {
        let total = checkpoint.total_bytes.ok_or_else(|| resume_error("分段断点缺少文件长度"))?;
        let mut next = 0_u64;
        let mut durable = 0_u64;
        if state.ranges.is_empty() || state.ranges.len() > 4 || checkpoint.etag.is_none() {
            return Err(resume_error("分段断点结构无效，请重新下载"));
        }
        for range in &state.ranges {
            if range.start != next || range.end_exclusive <= range.start
                || !(range.start..=range.end_exclusive).contains(&range.durable_end)
                || range.sha256.len() != 64 || !range.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(resume_error("分段断点区间或摘要无效，请重新下载"));
            }
            durable = durable.checked_add(range.durable_end - range.start)
                .ok_or_else(|| resume_error("分段断点长度溢出"))?;
            next = range.end_exclusive;
        }
        if next != total || durable != checkpoint.durable_bytes
            || (checkpoint.data_complete && durable != total) {
            return Err(resume_error("分段断点长度不一致，请重新下载"));
        }
    }
    let directory = std::fs::canonicalize(&spec.target.directory)
        .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    if checkpoint.part_path.parent() != Some(directory.as_path())
        || !checkpoint
            .part_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                n.starts_with(&format!(".bitdloader-{}-", checkpoint.task_id.as_str()))
                    && n.ends_with(".part")
            })
    {
        return Err(resume_error("断点文件不在原下载目录内，请重新下载"));
    }
    Ok(())
}

/// Open an owned prefix without changing the original file or truncating tails.
pub(crate) fn open_export_source(
    checkpoint: &Checkpoint,
    spec: &TaskSpec,
    store: &TaskStore,
) -> Result<std::fs::File, TaskError> {
    let open = || -> Result<std::fs::File, DownloadFailure> {
        validate_checkpoint(checkpoint, spec)?;
        let file = open_checked(&checkpoint.part_path, &checkpoint.identity, false, true)?;
        store
            .artifacts()
            .verify_temporary(&checkpoint.task_id, &checkpoint.part_path, &file)
            .map_err(DownloadFailure::Error)?;
        let required_length = checkpoint.segments.as_ref().map_or(checkpoint.durable_bytes, |state| {
            state.ranges.iter().filter(|range| range.durable_end > range.start)
                .map(|range| range.durable_end).max().unwrap_or(0)
        });
        if file
            .metadata()
            .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?
            .len()
            < required_length
        {
            return Err(resume_error("临时文件短于可靠断点，无法导出"));
        }
        Ok(file)
    };
    open().map_err(|failure| match failure {
        DownloadFailure::Error(error) => error,
        DownloadFailure::Cancelled => unreachable!("opening an export source is synchronous"),
    })
}

async fn restore(
    checkpoint: &Checkpoint,
    spec: &TaskSpec,
    cancel: &CancellationToken,
    store: &TaskStore,
) -> Result<(File, Sha256), DownloadFailure> {
    validate_checkpoint(checkpoint, spec)?;
    let standard_file = open_checked(&checkpoint.part_path, &checkpoint.identity, true, false)?;
    store
        .artifacts()
        .verify_temporary(&checkpoint.task_id, &checkpoint.part_path, &standard_file)
        .map_err(DownloadFailure::Error)?;
    let mut file = File::from_std(standard_file);
    let length = file
        .metadata()
        .await
        .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?
        .len();
    if length < checkpoint.durable_bytes {
        return Err(resume_error("恢复文件短于可靠断点，请重新下载"));
    }
    let hasher = hash_prefix(&mut file, checkpoint, cancel).await?;
    if length > checkpoint.durable_bytes {
        file.set_len(checkpoint.durable_bytes)
            .await
            .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
        file.sync_all()
            .await
            .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    }
    file.seek(SeekFrom::Start(checkpoint.durable_bytes))
        .await
        .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    Ok((file, hasher))
}

async fn hash_prefix(
    file: &mut File,
    checkpoint: &Checkpoint,
    cancel: &CancellationToken,
) -> Result<Sha256, DownloadFailure> {
    let mut hasher = Sha256::new();
    let mut remaining = checkpoint.durable_bytes;
    let mut buffer = vec![0u8; BUFFER_SIZE];
    while remaining > 0 {
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        let count = remaining.min(buffer.len() as u64) as usize;
        let read = file
            .read(&mut buffer[..count])
            .await
            .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
        if read == 0 {
            return Err(resume_error("恢复文件缺少已记录的数据，请重新下载"));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    if format!("{:x}", hasher.clone().finalize()) != checkpoint.prefix_sha256 {
        return Err(resume_error("已下载的数据被修改，不能安全续传，请重新下载"));
    }
    Ok(hasher)
}

pub(super) fn check_encoding(response: &Response) -> Result<(), DownloadFailure> {
    if response
        .headers()
        .get(CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(resume_error(
            "服务器返回了压缩表示，当前无法安全保存可续传断点",
        ));
    }
    Ok(())
}

fn check_range(
    response: &Response,
    checkpoint: &Checkpoint,
) -> Result<(u64, u64), DownloadFailure> {
    if response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("multipart/byteranges"))
    {
        return Err(resume_error("当前续传不接受多段响应，已保留原断点"));
    }
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err(resume_error(match response.status() {
            StatusCode::OK => "服务器未返回续传区间或远端文件已变化；已保留原断点，请重新下载",
            StatusCode::RANGE_NOT_SATISFIABLE => {
                "服务器无法满足断点范围，远端文件可能已变化，请重新下载"
            }
            _ => "服务器未提供有效的续传响应，已保留原断点",
        }));
    }
    if strong_etag(response).as_ref() != checkpoint.etag.as_ref()
        || hash(response.url().as_str()) != checkpoint.final_url_fingerprint
    {
        return Err(resume_error(
            "远端文件标识或最终地址已变化，已保留原断点，请重新下载",
        ));
    }
    let raw = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes "))
        .ok_or_else(|| resume_error("续传响应缺少有效 Content-Range"))?;
    let (span, total) = raw
        .split_once('/')
        .ok_or_else(|| resume_error("服务器返回了无效的续传区间"))?;
    let (start, end) = span
        .split_once('-')
        .ok_or_else(|| resume_error("服务器返回了无效的续传区间"))?;
    let parse = |v: &str| {
        if v.is_empty() || !v.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(resume_error("服务器返回了无效的续传区间"));
        }
        v.parse::<u64>()
            .map_err(|_| resume_error("服务器返回了无效的续传区间"))
    };
    let (start, end, total) = (parse(start)?, parse(end)?, parse(total)?);
    if start != checkpoint.durable_bytes
        || end < start
        || end >= total
        || checkpoint.total_bytes.is_some_and(|old| old != total)
    {
        return Err(resume_error("续传起点或文件总长度不匹配，已保留原断点"));
    }
    if let Some(value) = response.headers().get(CONTENT_LENGTH) {
        if value.to_str().ok().and_then(|v| v.parse::<u64>().ok()) != Some(end - start + 1) {
            return Err(resume_error("续传响应长度与区间不匹配"));
        }
    }
    Ok((end + 1, total))
}

async fn attempt_download(
    spec: &TaskSpec,
    id: &TaskId,
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: &Arc<DiagnosticRecorder>,
    store: Arc<TaskStore>,
    mut initial_response: Option<Response>,
) -> Result<DownloadOutcome, DownloadFailure> {
    let mut previous = store.load_resume(id).map_err(DownloadFailure::Error)?;
    if let (Some(checkpoint), Some(name)) = (&mut previous, &spec.target.name) {
        checkpoint.file_name = name.clone();
    }
    send_update(
        updates,
        cancel,
        DownloadUpdate {
            status: TaskStatus::Preparing,
            total_bytes: previous.as_ref().and_then(|cp| cp.total_bytes),
            completed_bytes: previous.as_ref().map_or(0, |cp| cp.durable_bytes),
            download_bytes_per_sec: 0,
            eta_seconds: None,
            file_name: previous.as_ref().map(|cp| cp.file_name.clone()),
            range_supported: None,
            active_connections: 0,
        },
    )
    .await?;
    // A successful no-clobber commit can precede saving Completed. Reconcile
    // its actual file identity instead of downloading or deleting that file.
    if let Some(cp) = &previous {
        if cp.data_complete && !cp.part_path.exists() {
            if let Some(path) = &cp.output_path {
                if cp.request_fingerprint != fingerprint(spec)
                    || cp.total_bytes != Some(cp.durable_bytes)
                {
                    return Err(resume_error("成品提交记录与任务不匹配"));
                }
                let directory = std::fs::canonicalize(&spec.target.directory)
                    .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
                if path.parent() != Some(directory.as_path()) {
                    return Err(resume_error("成品路径与保存目录不匹配"));
                }
                let mut file = File::from_std(open_checked(path, &cp.identity, false, false)?);
                if file
                    .metadata()
                    .await
                    .map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?
                    .len()
                    != cp.durable_bytes
                {
                    return Err(resume_error("已提交成品的长度已变化"));
                }
                hash_prefix(&mut file, cp, cancel).await?;
                drop(file);
                if let Some(checksum) = &spec.checksum {
                    verify_checksum(path, checksum.algorithm, &checksum.expected, cancel).await?;
                }
                store
                    .artifacts()
                    .confirm_output(id, path)
                    .map_err(DownloadFailure::Error)?;
                recorder.restored(cp.durable_bytes);
                return Ok(DownloadOutcome {
                    file_name: path.file_name().unwrap().to_string_lossy().into_owned(),
                    completed_bytes: cp.durable_bytes,
                    total_bytes: cp.total_bytes,
                });
            }
        }
    }
    let mut restored = if let Some(cp) = &previous {
        if !cp.info(spec).can_resume {
            return Err(resume_error(cp.info(spec).reason.as_deref().unwrap()));
        }
        recorder.stage(DiagnosticStage::Verifying, "正在核对本地断点数据");
        let _timer = recorder.measure(TimingKind::Verify);
        let (file, hasher) = restore(cp, spec, cancel, &store).await?;
        recorder.restored(cp.durable_bytes);
        Some((
            file,
            Session {
                checkpoint: cp.clone(),
                hasher,
                store: store.clone(),
                saved_at: Instant::now(),
            },
        ))
    } else {
        None
    };
    loop {
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        if restored
            .as_ref()
            .is_some_and(|(_, session)| session.checkpoint.data_complete)
        {
            break;
        }
        let cp = restored.as_ref().map(|(_, s)| &s.checkpoint);
        let offset = cp.map_or(0, |c| c.durable_bytes);
        send_update(
            updates,
            cancel,
            DownloadUpdate {
                status: TaskStatus::Preparing,
                total_bytes: cp.and_then(|c| c.total_bytes),
                completed_bytes: offset,
                download_bytes_per_sec: 0,
                eta_seconds: None,
                file_name: cp.map(|c| c.file_name.clone()),
                range_supported: None,
                active_connections: 0,
            },
        )
        .await?;
        recorder.stage(DiagnosticStage::Requesting, "正在请求并核对 HTTP 响应");
        let mut request = client.get(url.clone()).headers(headers.clone());
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-")).header(
                IF_RANGE,
                cp.and_then(|c| c.etag.as_ref())
                    .ok_or_else(|| resume_error("断点缺少强 ETag，请重新下载"))?,
            );
        }
        recorder.waiting_for_response();
        let request_timer = recorder.measure(TimingKind::Request);
        let mut response = if let Some(response) = initial_response.take() {
            response
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                result = request.send() => result.map_err(|e| request_failure(e, TaskErrorStage::Connecting))?,
            }
        };
        drop(request_timer);
        let status = response.status();
        recorder.response(status.as_u16(), response.url().scheme() == "https");
        // A complete response or a rejected range can indicate a changed remote
        // file. Other HTTP failures are request failures, not corrupt checkpoints.
        let expected_status = if offset > 0 {
            matches!(
                status,
                StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
            )
        } else {
            status == StatusCode::OK
        };
        if !expected_status {
            return Err(response_failure(&response, &headers));
        }
        let (response_end, total) = if offset > 0 {
            let (end, total) = check_range(&response, cp.unwrap())?;
            (Some(end), Some(total))
        } else {
            (response.content_length(), response.content_length())
        };
        check_encoding(&response)?;
        if restored.is_none() {
            tokio::fs::create_dir_all(&spec.target.directory)
                .await
                .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
            let temp = tempfile::Builder::new()
                .prefix(&format!(".bitdloader-{}-", id.as_str()))
                .suffix(".part")
                .tempfile_in(&spec.target.directory)
                .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
            store
                .artifacts()
                .record_temporary(id, temp.path(), temp.as_file())
                .map_err(DownloadFailure::Error)?;
            let identity = file_identity(temp.as_file()).map_err(DownloadFailure::Error)?;
            let path = std::fs::canonicalize(temp.path())
                .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
            let (file, _) = temp
                .keep()
                .map_err(|e| storage_failure(e.error, TaskErrorStage::Writing))?;
            let checkpoint = Checkpoint {
                version: 1,
                task_id: id.clone(),
                generation: uuid::Uuid::new_v4().to_string(),
                sequence: 0,
                part_path: path,
                identity,
                request_fingerprint: fingerprint(spec),
                final_url_fingerprint: hash(response.url().as_str()),
                file_name: spec
                    .target
                    .name
                    .clone()
                    .unwrap_or_else(|| response_filename(&response)),
                etag: strong_etag(&response),
                total_bytes: total,
                durable_bytes: 0,
                prefix_sha256: hash([]),
                data_complete: false,
                output_path: None,
                segments: None,
            };
            restored = Some((
                File::from_std(file),
                Session {
                    checkpoint,
                    hasher: Sha256::new(),
                    store: store.clone(),
                    saved_at: Instant::now(),
                },
            ));
        }
        let (writer, session) = restored.as_mut().unwrap();
        session.checkpoint.total_bytes = total;
        if offset == 0 {
            session.checkpoint.etag = strong_etag(&response);
            session.checkpoint.final_url_fingerprint = hash(response.url().as_str());
        }
        session.checkpoint(writer, offset, false).await?;
        let mut progress = Progress::new(
            session.checkpoint.file_name.clone(),
            total,
            (offset > 0).then_some(true),
        );
        progress.completed = offset;
        progress.initial_bytes = offset;
        progress.last_bytes = offset;
        progress.response_end = response_end;
        recorder.stage(
            DiagnosticStage::Downloading,
            if offset > 0 {
                "验证通过，从可靠断点继续下载"
            } else {
                "开始下载并保存恢复断点"
            },
        );
        let transfer = match progress
            .emit(updates, cancel, TaskStatus::Downloading, 1)
            .await
        {
            Ok(()) => {
                transfer_body(
                    &mut response,
                    writer,
                    spec,
                    &mut progress,
                    cancel,
                    updates,
                    recorder,
                    Some(session),
                )
                .await
            }
            Err(error) => Err(error),
        };
        drop(response);
        let transfer = transfer.and_then(|()| {
            if response_end.is_some_and(|end| progress.completed != end) {
                Err(failure(
                    TaskErrorCode::Network,
                    TaskErrorStage::Downloading,
                    "服务器提前结束响应，已保留断点",
                    None,
                    true,
                ))
            } else {
                Ok(())
            }
        });
        let complete = transfer.is_ok() && total.is_none_or(|total| total == progress.completed);
        // Flush and join writes even on cancellation/error. If this fails, the
        // preceding checkpoint remains the only authoritative prefix.
        if let Err(checkpoint_failure) = session
            .checkpoint(writer, progress.completed, complete)
            .await
        {
            return match transfer {
                Err(DownloadFailure::Error(mut original)) => {
                    let detail = original.detail.get_or_insert_with(String::new);
                    detail.push_str(&format!(
                        "；最新断点保存失败：{checkpoint_failure:?}；将仅保留上一可靠断点"
                    ));
                    original.retryable = false;
                    Err(DownloadFailure::Error(original))
                }
                _ => Err(checkpoint_failure),
            };
        }
        if cancel.is_cancelled() {
            return Err(DownloadFailure::Cancelled);
        }
        transfer?;
        if complete {
            break;
        }
    }
    let (writer, session) = restored.unwrap();
    finish_download(writer, session.checkpoint, spec, id, cancel, updates, recorder, store).await
}

pub(super) async fn finish_download(
    mut writer: File,
    cp: Checkpoint,
    spec: &TaskSpec,
    id: &TaskId,
    cancel: &CancellationToken,
    updates: &Sender<DownloadUpdate>,
    recorder: &Arc<DiagnosticRecorder>,
    store: Arc<TaskStore>,
) -> Result<DownloadOutcome, DownloadFailure> {
    writer
        .flush()
        .await
        .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
    let standard_file = writer.into_std().await;
    if let Some(checksum) = &spec.checksum {
        recorder.stage(DiagnosticStage::Verifying, "正在校验完整下载文件");
        send_update(
            updates,
            cancel,
            DownloadUpdate {
                status: TaskStatus::Verifying,
                total_bytes: cp.total_bytes,
                completed_bytes: cp.durable_bytes,
                download_bytes_per_sec: 0,
                eta_seconds: None,
                file_name: Some(cp.file_name.clone()),
                range_supported: None,
                active_connections: 0,
            },
        )
        .await?;
        let _timer = recorder.measure(TimingKind::Verify);
        verify_checksum(
            &cp.part_path,
            checksum.algorithm,
            &checksum.expected,
            cancel,
        )
        .await?;
    }
    if cancel.is_cancelled() {
        return Err(DownloadFailure::Cancelled);
    }
    // Recheck the pathname immediately before handing it to tempfile's existing
    // no-clobber commit. Failures retain the durable .part instead of RAII deletion.
    let current = open_checked(&cp.part_path, &cp.identity, false, false)?;
    drop(current);
    let path = tempfile::TempPath::try_from_path(cp.part_path.clone())
        .map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
    let mut temp = NamedTempFile::from_parts(standard_file, path);
    temp.disable_cleanup(true);
    let tracker = CommitTracker {
        store: store.clone(),
        checkpoint: Mutex::new(cp.clone()),
    };
    recorder.stage(DiagnosticStage::Saving, "正在提交最终下载文件");
    let _timer = recorder.measure(TimingKind::Save);
    let filename = persist_file(
        temp,
        &spec.target.directory,
        &spec.target.name.clone().unwrap_or(cp.file_name),
        spec.options.file_conflict,
        cancel,
        id,
        Some(&tracker),
    )?;
    Ok(DownloadOutcome {
        file_name: filename,
        completed_bytes: cp.durable_bytes,
        total_bytes: cp.total_bytes,
    })
}

struct CommitTracker {
    store: Arc<TaskStore>,
    checkpoint: Mutex<Checkpoint>,
}
impl DownloadFileTracker for CommitTracker {
    fn record_temporary(
        &self,
        id: &TaskId,
        path: &Path,
        file: &std::fs::File,
    ) -> Result<(), TaskError> {
        self.store.artifacts().record_temporary(id, path, file)
    }
    fn prepare_output(
        &self,
        id: &TaskId,
        path: &Path,
        file: &std::fs::File,
    ) -> Result<(), TaskError> {
        self.store.artifacts().prepare_output(id, path, file)?;
        let mut checkpoint = self
            .checkpoint
            .lock()
            .map_err(|_| store_error("无法记录成品提交状态"))?;
        let directory =
            std::fs::canonicalize(path.parent().ok_or_else(|| store_error("成品路径无效"))?)
                .map_err(|_| store_error("无法确认成品目录"))?;
        checkpoint.output_path = Some(
            directory.join(
                path.file_name()
                    .ok_or_else(|| store_error("成品名称无效"))?,
            ),
        );
        checkpoint.sequence = checkpoint.sequence.saturating_add(1);
        self.store.save_resume(&checkpoint)
    }
    fn confirm_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        self.store.artifacts().confirm_output(id, path)
    }
    fn discard_output(&self, id: &TaskId, path: &Path) -> Result<(), TaskError> {
        self.store.artifacts().discard_output(id, path)
    }
}

pub(crate) fn store_error(message: &str) -> TaskError {
    TaskError {
        code: TaskErrorCode::Storage,
        stage: TaskErrorStage::Restoring,
        message: message.into(),
        detail: None,
        retryable: false,
    }
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
