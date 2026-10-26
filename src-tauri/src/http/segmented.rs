//! Verified byte ranges share one owned file and one serialized durable writer.
//! Network workers never own metadata or commit a file independently.
use super::{resume::*, *};
use crate::{artifacts::file_identity, diagnostics::{RequestOutcome, RequestPhase}, storage::TaskStore};
use reqwest::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE, RANGE};
use std::io::SeekFrom;
use tokio::{io::AsyncSeekExt, sync::Mutex, task::JoinSet};

const MIN_RANGE: u64 = 1024 * 1024;
const ADAPT_WINDOW: Duration = Duration::from_secs(3);

pub(super) struct Probe {
    total: u64,
    etag: String,
    final_url: String,
    file_name: String,
    partitions: usize,
}

pub(super) enum ProbeResult {
    Supported(Probe),
    /// A server ignoring Range can supply the very same 200 response to the
    /// single-stream engine; don't discard it and make a duplicate full GET.
    Single(Option<Response>),
}

fn connection_limit(spec: &TaskSpec) -> usize {
    match &spec.protocol {
        ProtocolSpec::Http { options, .. } => options.max_connections.map_or(4, |v| v.get() as usize).clamp(1, 4),
        _ => 1,
    }
}

fn range_header(response: &Response) -> Option<(u64, u64, u64)> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?.strip_prefix("bytes ")?;
    let (span, total) = value.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let number = |value: &str| -> Option<u64> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
        value.parse().ok()
    };
    let (start, end, total) = (number(start)?, number(end)?, number(total)?);
    (start <= end && end < total).then_some((start, end.checked_add(1)?, total))
}

fn single_part(response: &Response) -> bool {
    !response.headers().get(CONTENT_TYPE).and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("multipart/byteranges"))
}

pub(super) async fn probe(
    client: &Client, url: &Url, headers: &HeaderMap, cancel: &CancellationToken,
    recorder: &Arc<DiagnosticRecorder>, spec: &TaskSpec,
) -> Result<ProbeResult, DownloadFailure> {
    recorder.stage(DiagnosticStage::Requesting, "正在验证服务器的分段下载能力");
    recorder.waiting_for_response();
    let timer = recorder.measure(TimingKind::Request);
    let mut response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
        response = client.get(url.clone()).headers(headers.clone()).header(RANGE, "bytes=0-0").send() =>
            response.map_err(|error| request_failure(error, TaskErrorStage::Connecting))?,
    };
    drop(timer);
    let status = response.status();
    recorder.response(status.as_u16(), response.url().scheme() == "https");
    if status == StatusCode::OK {
        return Ok(ProbeResult::Single(Some(response)));
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Ok(ProbeResult::Single(None));
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(response_failure(&response, headers));
    }
    let Some((0, 1, total)) = range_header(&response) else {
        return Ok(ProbeResult::Single(None));
    };
    if !single_part(&response) || check_encoding(&response).is_err()
        || response.headers().get(CONTENT_LENGTH).is_some_and(|value| value.to_str().ok().and_then(|v| v.parse::<u64>().ok()) != Some(1)) {
        return Ok(ProbeResult::Single(None));
    }
    let Some(etag) = strong_etag(&response) else { return Ok(ProbeResult::Single(None)); };
    let partitions = connection_limit(spec).min((total / MIN_RANGE) as usize);
    if partitions < 2 { return Ok(ProbeResult::Single(None)); }
    let final_url = hash(response.url().as_str());
    let file_name = spec.target.name.clone().unwrap_or_else(|| response_filename(&response));
    let mut received = 0_u64;
    loop {
        let _wait = recorder.measure(TimingKind::NetworkWait);
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
            chunk = response.chunk() => chunk.map_err(|error| request_failure(error, TaskErrorStage::Downloading))?,
        };
        let Some(chunk) = chunk else { break; };
        received = received.saturating_add(chunk.len() as u64);
        if received > 1 { return Ok(ProbeResult::Single(None)); }
    }
    if received != 1 { return Ok(ProbeResult::Single(None)); }
    recorder.stage(DiagnosticStage::Requesting, "服务器已通过实际 Range 响应及强 ETag 验证");
    Ok(ProbeResult::Supported(Probe { total, etag, final_url, file_name, partitions }))
}

struct RangeWriter {
    file: File,
    checkpoint: Checkpoint,
    ends: Vec<u64>,
    hashers: Vec<Sha256>,
    store: Arc<TaskStore>,
    saved_at: Instant,
}

impl RangeWriter {
    fn completed(&self) -> u64 {
        self.checkpoint.segments.as_ref().unwrap().ranges.iter().zip(&self.ends)
            .map(|(range, end)| end - range.start).sum()
    }
    fn complete(&self) -> bool {
        self.checkpoint.segments.as_ref().unwrap().ranges.iter().zip(&self.ends)
            .all(|(range, end)| *end == range.end_exclusive)
    }
    fn due(&self) -> bool {
        self.completed() > self.checkpoint.durable_bytes
            && (self.saved_at.elapsed() >= Duration::from_secs(5)
                || self.completed().saturating_sub(self.checkpoint.durable_bytes) >= 8 * 1024 * 1024)
    }
    async fn save(&mut self, complete: bool, cancel: &CancellationToken) -> Result<(), DownloadFailure> {
        // Holding the only writer lock excludes all seeks/writes while sync and
        // the metadata transaction establish a coherent set of durable ranges.
        self.file.flush().await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
        self.file.sync_all().await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
        let mut next = self.checkpoint.clone();
        for ((range, end), hasher) in next.segments.as_mut().unwrap().ranges.iter_mut().zip(&self.ends).zip(&self.hashers) {
            range.durable_end = *end;
            range.sha256 = format!("{:x}", hasher.clone().finalize());
        }
        next.sequence = next.sequence.saturating_add(1);
        next.durable_bytes = self.completed();
        next.data_complete = complete;
        if complete {
            let total = next.total_bytes.unwrap();
            self.file.set_len(total).await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
            self.file.sync_all().await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
            next.prefix_sha256 = format!("{:x}", hash_span(&mut self.file, 0, total, cancel).await?.finalize());
        }
        let store = self.store.clone();
        let saved = next.clone();
        tokio::task::spawn_blocking(move || store.save_resume(&saved)).await
            .map_err(|_| resume_error("保存分段断点的后台任务未能完成"))?
            .map_err(DownloadFailure::Error)?;
        self.checkpoint = next;
        self.saved_at = Instant::now();
        Ok(())
    }
}

async fn hash_span(file: &mut File, start: u64, end: u64, cancel: &CancellationToken) -> Result<Sha256, DownloadFailure> {
    file.seek(SeekFrom::Start(start)).await.map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
    let mut remaining = end - start;
    let mut buffer = vec![0_u8; BUFFER_SIZE];
    let mut hasher = Sha256::new();
    while remaining > 0 {
        if cancel.is_cancelled() { return Err(DownloadFailure::Cancelled); }
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..wanted]).await.map_err(|e| storage_failure(e, TaskErrorStage::Restoring))?;
        if read == 0 { return Err(resume_error("分段文件短于可靠区间，请重新下载")); }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(hasher)
}

async fn restore_ranges(cp: Checkpoint, spec: &TaskSpec, store: Arc<TaskStore>, cancel: &CancellationToken) -> Result<RangeWriter, DownloadFailure> {
    validate_checkpoint(&cp, spec)?;
    if !cp.info(spec).can_resume { return Err(resume_error("分段断点与当前任务不匹配，请重新下载")); }
    let standard = open_checked(&cp.part_path, &cp.identity, true, false)?;
    store.artifacts().verify_temporary(&cp.task_id, &cp.part_path, &standard).map_err(DownloadFailure::Error)?;
    let mut file = File::from_std(standard);
    let mut ends = Vec::new();
    let mut hashers = Vec::new();
    for range in &cp.segments.as_ref().unwrap().ranges {
        let hasher = hash_span(&mut file, range.start, range.durable_end, cancel).await?;
        if format!("{:x}", hasher.clone().finalize()) != range.sha256 {
            return Err(resume_error("已下载分段被修改，不能安全续传，请重新下载"));
        }
        ends.push(range.durable_end);
        hashers.push(hasher);
    }
    Ok(RangeWriter { file, checkpoint: cp, ends, hashers, store, saved_at: Instant::now() })
}

async fn new_ranges(probe: Probe, spec: &TaskSpec, id: &TaskId, store: Arc<TaskStore>, cancel: &CancellationToken) -> Result<RangeWriter, DownloadFailure> {
    if cancel.is_cancelled() { return Err(DownloadFailure::Cancelled); }
    tokio::fs::create_dir_all(&spec.target.directory).await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
    let temp = tempfile::Builder::new().prefix(&format!(".bitdloader-{}-", id.as_str()))
        .suffix(".part").tempfile_in(&spec.target.directory).map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
    store.artifacts().record_temporary(id, temp.path(), temp.as_file()).map_err(DownloadFailure::Error)?;
    let identity = file_identity(temp.as_file()).map_err(DownloadFailure::Error)?;
    let part_path = std::fs::canonicalize(temp.path()).map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
    let (file, _) = temp.keep().map_err(|e| storage_failure(e.error, TaskErrorStage::Writing))?;
    let ranges = (0..probe.partitions).map(|index| {
        let start = probe.total / probe.partitions as u64 * index as u64;
        let end_exclusive = if index + 1 == probe.partitions { probe.total } else { probe.total / probe.partitions as u64 * (index + 1) as u64 };
        SegmentRange { start, end_exclusive, durable_end: start, sha256: hash([]) }
    }).collect::<Vec<_>>();
    let ends = ranges.iter().map(|range| range.start).collect();
    let hashers = ranges.iter().map(|_| Sha256::new()).collect();
    let checkpoint = Checkpoint { version: 1, task_id: id.clone(), generation: uuid::Uuid::new_v4().to_string(), sequence: 0,
        part_path, identity, request_fingerprint: fingerprint(spec), final_url_fingerprint: probe.final_url,
        file_name: probe.file_name, etag: Some(probe.etag), total_bytes: Some(probe.total), durable_bytes: 0,
        prefix_sha256: String::new(), data_complete: false, output_path: None, segments: Some(SegmentState { ranges }) };
    let mut writer = RangeWriter { file: File::from_std(file), checkpoint, ends, hashers, store, saved_at: Instant::now() };
    writer.save(false, cancel).await?;
    Ok(writer)
}

struct SharedRate {
    start: tokio::time::Instant,
    reserved: u64,
    bytes_per_sec: Option<u64>,
}

async fn wait_rate(rate: &Mutex<SharedRate>, count: usize, cancel: &CancellationToken, recorder: &Arc<DiagnosticRecorder>) -> Result<(), DownloadFailure> {
    let deadline = {
        let mut rate = rate.lock().await;
        let Some(bytes_per_sec) = rate.bytes_per_sec else { return Ok(()); };
        rate.reserved = rate.reserved.saturating_add(count as u64);
        rate.start + Duration::from_secs_f64(rate.reserved as f64 / bytes_per_sec as f64)
    };
    if deadline > tokio::time::Instant::now() {
        let _timer = recorder.measure(TimingKind::RateLimit);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
            _ = sleep_until(deadline) => {},
        }
    }
    Ok(())
}

fn validate_response(response: &Response, cp: &Checkpoint, start: u64, end: u64, headers: &HeaderMap) -> Result<(), DownloadFailure> {
    if response.status() != StatusCode::PARTIAL_CONTENT {
        if !matches!(response.status(), StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE) {
            return Err(response_failure(response, headers));
        }
        return Err(resume_error("服务器未提供原文件的分段响应，已保留可靠区间，请重新下载"));
    }
    check_encoding(response)?;
    if !single_part(response) || strong_etag(response).as_ref() != cp.etag.as_ref()
        || hash(response.url().as_str()) != cp.final_url_fingerprint
        || range_header(response) != Some((start, end, cp.total_bytes.unwrap()))
        || response.headers().get(CONTENT_LENGTH).is_some_and(|value| value.to_str().ok().and_then(|v| v.parse::<u64>().ok()) != Some(end - start)) {
        return Err(resume_error("分段响应的区间、长度或文件版本不一致，已保留可靠数据"));
    }
    Ok(())
}

async fn worker(
    index: usize, writer: Arc<Mutex<RangeWriter>>, rate: Arc<Mutex<SharedRate>>,
    client: Client, url: Url, headers: HeaderMap, cancel: CancellationToken,
    recorder: Arc<DiagnosticRecorder>,
) -> Result<(), DownloadFailure> {
    let (cp, mut offset, end) = {
        let writer = writer.lock().await;
        (writer.checkpoint.clone(), writer.ends[index], writer.checkpoint.segments.as_ref().unwrap().ranges[index].end_exclusive)
    };
    recorder.segment_event(index, RequestPhase::Request, RequestOutcome::Started, None, "正在请求已验证文件区间");
    let _request_timer = recorder.measure(TimingKind::Request);
    let mut response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
        response = client.get(url).headers(headers.clone()).header(RANGE, format!("bytes={offset}-{}", end - 1))
            .header(IF_RANGE, cp.etag.as_ref().unwrap()).send() => response.map_err(|error| request_failure(error, TaskErrorStage::Connecting))?,
    };
    drop(_request_timer);
    recorder.segment_event(index, RequestPhase::ServerResponse, RequestOutcome::Received, Some(response.status().as_u16()), "已收到分段响应头");
    validate_response(&response, &cp, offset, end, &headers)?;
    recorder.segment_event(index, RequestPhase::ResponseValidation, RequestOutcome::Confirmed, Some(206), "区间、文件版本及长度验证通过");
    loop {
        let timer = recorder.measure(TimingKind::NetworkWait);
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
            chunk = response.chunk() => chunk.map_err(|error| request_failure(error, TaskErrorStage::Downloading))?,
        };
        drop(timer);
        let Some(chunk) = chunk else { break; };
        recorder.received(chunk.len() as u64);
        if offset.checked_add(chunk.len() as u64).is_none_or(|next| next > end) {
            return Err(resume_error("分段响应超出请求区间，未写入越界数据"));
        }
        let slice_size = {
            let rate = rate.lock().await;
            rate.bytes_per_sec.map(|value| (value / 20).clamp(1, BUFFER_SIZE as u64) as usize).unwrap_or(BUFFER_SIZE)
        };
        for bytes in chunk.chunks(slice_size) {
            wait_rate(&rate, bytes.len(), &cancel, &recorder).await?;
            if cancel.is_cancelled() { return Err(DownloadFailure::Cancelled); }
            let timer = recorder.measure(TimingKind::Write);
            {
                let mut writer = writer.lock().await;
                // Don't cancel seek/write futures: all Tokio blocking-pool I/O
                // must be flushed/joined before a task can release its lease.
                writer.file.seek(SeekFrom::Start(offset)).await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
                writer.file.write_all(bytes).await.map_err(|e| storage_failure(e, TaskErrorStage::Writing))?;
                writer.hashers[index].update(bytes);
                offset += bytes.len() as u64;
                writer.ends[index] = offset;
            }
            drop(timer);
            recorder.written(bytes.len() as u64);
        }
    }
    if offset != end {
        return Err(failure(TaskErrorCode::Network, TaskErrorStage::Downloading, "服务器提前结束分段响应，已保留可靠区间", None, true));
    }
    recorder.segment_event(index, RequestPhase::ResponseBody, RequestOutcome::Completed, Some(206), "分段响应接收完成");
    Ok(())
}

enum Adapt {
    Baseline { at: Instant, bytes: u64 },
    Trial { at: Instant, bytes: u64, baseline: f64 },
    Settled,
}

/// A retry reopens only committed ranges. Every worker is cancelled and joined
/// before saving the final checkpoint or returning any error.
#[allow(clippy::too_many_arguments)]
pub(super) async fn attempt(
    spec: &TaskSpec, id: &TaskId, client: &Client, url: &Url, headers: &HeaderMap,
    cancel: &CancellationToken, updates: &Sender<DownloadUpdate>, recorder: &Arc<DiagnosticRecorder>,
    store: Arc<TaskStore>, previous: Option<Checkpoint>, probe: Option<Probe>, retry: u32,
) -> Result<DownloadOutcome, DownloadFailure> {
    let mut state = if let Some(mut cp) = previous {
        if let Some(name) = &spec.target.name { cp.file_name = name.clone(); }
        recorder.stage(DiagnosticStage::Verifying, "正在逐区核对本地分段断点");
        let _timer = recorder.measure(TimingKind::Verify);
        let state = restore_ranges(cp, spec, store.clone(), cancel).await?;
        recorder.restored(state.completed());
        state
    } else { new_ranges(probe.ok_or_else(|| resume_error("缺少分段能力验证"))?, spec, id, store.clone(), cancel).await? };
    let mut progress = Progress::new(state.checkpoint.file_name.clone(), state.checkpoint.total_bytes, Some(true));
    progress.completed = state.completed();
    progress.initial_bytes = progress.completed;
    progress.last_bytes = progress.completed;
    let partitions = state.ends.len();
    let maximum = connection_limit(spec).min(partitions);
    let automatic = matches!(&spec.protocol, ProtocolSpec::Http { options, .. } if options.max_connections.is_none());
    // Congestion/timeout retries reduce concurrency while sharing the existing
    // task-level retry budget, never multiplying retries per individual range.
    let mut cap = if automatic { 2.min(maximum) } else { maximum };
    cap = (cap >> retry.min(2)).max(1);
    let mut adapt = if automatic && maximum >= 4 && retry == 0 { Adapt::Baseline { at: Instant::now(), bytes: progress.completed } } else { Adapt::Settled };
    if state.complete() {
        state.save(true, cancel).await?;
        return finish_download(state.file, state.checkpoint, spec, id, cancel, updates, recorder, store).await;
    }
    let rate = Arc::new(Mutex::new(SharedRate { start: tokio::time::Instant::now(), reserved: 0,
        bytes_per_sec: match spec.options.download_limit { RateLimit::BytesPerSecond(value) => Some(value.get()), _ => None } }));
    let shared = Arc::new(Mutex::new(state));
    let session_cancel = cancel.child_token();
    let mut workers = JoinSet::new();
    let mut tokens: Vec<Option<CancellationToken>> = (0..partitions).map(|_| None).collect();
    let mut ticker = interval(UPDATE_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut failure = None;
    recorder.stage(DiagnosticStage::Downloading, "正在并行接收已验证的文件分段");
    let transfer_timer = recorder.measure(TimingKind::Transfer);
    loop {
        if cancel.is_cancelled() { failure = Some(DownloadFailure::Cancelled); break; }
        {
            let state = shared.lock().await;
            for index in 0..partitions {
                if tokens.iter().filter(|token| token.is_some()).count() >= cap { break; }
                if tokens[index].is_some() || state.ends[index] == state.checkpoint.segments.as_ref().unwrap().ranges[index].end_exclusive { continue; }
                let token = session_cancel.child_token();
                tokens[index] = Some(token.clone());
                let (writer, rate, client, url, headers, recorder) = (shared.clone(), rate.clone(), client.clone(), url.clone(), headers.clone(), recorder.clone());
                workers.spawn(async move { (index, worker(index, writer, rate, client, url, headers, token, recorder).await) });
            }
        }
        let active = tokens.iter().filter(|token| token.is_some()).count() as u16;
        recorder.set_active_connections(active);
        if workers.is_empty() { break; }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { failure = Some(DownloadFailure::Cancelled); break; },
            result = workers.join_next() => {
                match result {
                    Some(Ok((index, result))) => {
                        let intentional_stop = tokens[index].as_ref().is_some_and(|token| token.is_cancelled());
                        tokens[index] = None;
                        match result {
                            Ok(()) => {},
                            Err(DownloadFailure::Cancelled) if intentional_stop && !cancel.is_cancelled() => {},
                            Err(error) => {
                                recorder.segment_event(index, RequestPhase::ResponseBody, RequestOutcome::Failed, None, "分段停止，正在保存可靠区间");
                                failure = Some(error); break;
                            }
                        }
                    }
                    Some(Err(_)) => { failure = Some(resume_error("分段下载后台任务未能完成，已停止下载")); break; },
                    None => break,
                }
            },
            _ = ticker.tick() => {
                let mut state = shared.lock().await;
                progress.completed = state.completed();
                if state.due() {
                    let _timer = recorder.measure(TimingKind::Save);
                    if let Err(error) = state.save(false, &session_cancel).await { failure = Some(error); break; }
                }
                let unfinished = state.checkpoint.segments.as_ref().unwrap().ranges.iter().zip(&state.ends)
                    .filter(|(range, end)| **end < range.end_exclusive).count();
                drop(state);
                match adapt {
                    Adapt::Baseline { at, bytes } if at.elapsed() >= ADAPT_WINDOW => {
                        if unfinished >= 4 {
                            let baseline = progress.completed.saturating_sub(bytes) as f64 / at.elapsed().as_secs_f64();
                            cap = 4.min(maximum);
                            adapt = Adapt::Trial { at: Instant::now(), bytes: progress.completed, baseline };
                            recorder.stage(DiagnosticStage::Downloading, "正在比较 4 连接的总吞吐收益");
                        } else { adapt = Adapt::Settled; }
                    }
                    Adapt::Trial { at, bytes, baseline } if at.elapsed() >= ADAPT_WINDOW => {
                        let trial = progress.completed.saturating_sub(bytes) as f64 / at.elapsed().as_secs_f64();
                        if trial < baseline * 1.10 {
                            cap = 2.min(maximum);
                            let mut retained = 0;
                            for token in tokens.iter().flatten() {
                                if retained >= cap { token.cancel(); } else { retained += 1; }
                            }
                            recorder.stage(DiagnosticStage::Downloading, "增加连接未带来明显收益，已降低至 2 连接");
                        } else {
                            recorder.stage(DiagnosticStage::Downloading, "4 连接总吞吐改善，继续并行下载");
                        }
                        adapt = Adapt::Settled;
                    }
                    _ => {},
                }
                recorder.set_active_connections(active);
                recorder.sample(false);
                if let Err(error) = progress.emit(updates, cancel, TaskStatus::Downloading, active).await { failure = Some(error); break; }
            },
        }
    }
    session_cancel.cancel();
    // Never abort workers: join their in-flight seeks/writes and flush below.
    while let Some(result) = workers.join_next().await {
        if let Ok((_, Err(error))) = result {
            if failure.is_none() && !matches!(error, DownloadFailure::Cancelled) { failure = Some(error); }
        } else if result.is_err() && failure.is_none() {
            failure = Some(resume_error("分段下载后台任务未能正常结束"));
        }
    }
    recorder.set_active_connections(0);
    drop(transfer_timer);
    let shared = Arc::try_unwrap(shared).map_err(|_| resume_error("分段写入会话未能正常关闭"))?;
    let mut state = shared.into_inner();
    progress.completed = state.completed();
    let complete = failure.is_none() && !cancel.is_cancelled() && state.complete();
    // Ignore the now-cancelled session token for flushing and metadata. A pause
    // must still finish all I/O; final whole-file hashing remains cancellable.
    let checkpoint_cancel = if complete { cancel.clone() } else { CancellationToken::new() };
    let _timer = recorder.measure(TimingKind::Save);
    if let Err(error) = state.save(complete, &checkpoint_cancel).await {
        return Err(error);
    }
    drop(_timer);
    if cancel.is_cancelled() { return Err(DownloadFailure::Cancelled); }
    if let Some(error) = failure { return Err(error); }
    if !complete { return Err(resume_error("部分文件区间尚未完成，已保留断点")); }
    recorder.body_finished();
    recorder.sample(true);
    progress.emit(updates, cancel, TaskStatus::Downloading, 0).await?;
    finish_download(state.file, state.checkpoint, spec, id, cancel, updates, recorder, store).await
}
