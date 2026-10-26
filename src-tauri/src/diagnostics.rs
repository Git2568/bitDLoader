//! Bounded per-run HTTP diagnostics. Timings describe operations we actually
//! measure; DNS, TCP, TLS and first-byte timings are deliberately not inferred.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::core::{
    ProtocolSpec, ProxyChoice, RateLimit, TaskError, TaskErrorCode, TaskErrorStage, TaskId,
    TaskSpec, TaskStatus,
};

const MAX_EVENTS: usize = 100;
const MAX_SAMPLES: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStage {
    Queued,
    Requesting,
    Downloading,
    RetryWait,
    Saving,
    Verifying,
    Completed,
    Failed,
    Cancelled,
    Paused,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCertainty {
    Confirmed,
    Suspected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct DiagnosticMetrics {
    pub completed_bytes: u64,
    pub received_bytes: u64,
    pub transferred_bytes: u64,
    pub current_bytes_per_sec: u64,
    pub last_bytes_per_sec: u64,
    pub average_bytes_per_sec: u64,
    pub peak_bytes_per_sec: u64,
    pub queue_ms: u64,
    pub request_ms: u64,
    pub network_wait_ms: u64,
    pub write_ms: u64,
    pub rate_limit_ms: u64,
    pub save_ms: u64,
    pub verify_ms: u64,
    pub transfer_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedSample {
    pub at_ms: u64,
    pub attempt: u32,
    pub bytes_per_sec: u64,
    pub completed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticEvent {
    pub at_ms: u64,
    pub stage: DiagnosticStage,
    pub attempt: u32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPhase {
    Request,
    ProxyConnect,
    TlsHandshake,
    ServerResponse,
    ResponseBody,
    ResponseValidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestOutcome {
    Started,
    Received,
    Confirmed,
    Completed,
    Failed,
    Interrupted,
    Unobserved,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestEvent {
    pub phase: RequestPhase,
    pub outcome: RequestOutcome,
    /// Only actual observed status codes belong here, never inferred CONNECT 200s.
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticFinding {
    pub certainty: FindingCertainty,
    pub code: String,
    pub title: String,
    pub evidence: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDiagnostics {
    pub task_id: TaskId,
    pub revision: u64,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub stage: DiagnosticStage,
    pub stage_started_at_ms: u64,
    pub attempt: u32,
    pub retry_count: u32,
    pub max_retries: u32,
    pub active_connections: u16,
    #[serde(default)]
    pub peak_active_connections: u16,
    pub http_status: Option<u16>,
    pub last_data_at_ms: Option<u64>,
    pub limit_bytes_per_sec: Option<u64>,
    pub proxy_mode: String,
    pub metrics: DiagnosticMetrics,
    pub samples: Vec<SpeedSample>,
    pub events: Vec<DiagnosticEvent>,
    pub findings: Vec<DiagnosticFinding>,
    pub last_error: Option<TaskError>,
}

/// Scoped operation measurements include elapsed time even when an operation
/// returns an error or its future is dropped by cancellation.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TimingKind {
    Request,
    NetworkWait,
    Write,
    RateLimit,
    Save,
    Verify,
    Transfer,
}

#[derive(Debug)]
struct ActiveTiming {
    id: u64,
    kind: TimingKind,
    since: Instant,
}

#[derive(Debug)]
struct RecorderState {
    value: TaskDiagnostics,
    created: Instant,
    active: Vec<ActiveTiming>,
    next_timing_id: u64,
    elapsed: [Duration; 7],
    speed_at: Instant,
    speed_bytes: u64,
    smoothed_speed: f64,
    statuses: Vec<u16>,
    endpoint_sampled: bool,
    https_request: bool,
    body_started: bool,
    body_finished: bool,
    received_at_request_start: u64,
}

#[derive(Debug)]
pub struct DiagnosticRecorder {
    state: Mutex<RecorderState>,
}

pub(crate) struct TimingGuard {
    recorder: Arc<DiagnosticRecorder>,
    id: u64,
}

impl Drop for TimingGuard {
    fn drop(&mut self) {
        let mut state = self.recorder.lock();
        if let Some(index) = state.active.iter().position(|timer| timer.id == self.id) {
            let timer = state.active.remove(index);
            let index = timer.kind as usize;
            state.elapsed[index] = state.elapsed[index].saturating_add(timer.since.elapsed());
            let elapsed = state.elapsed[index];
            set_timing(&mut state.value.metrics, timer.kind, millis(elapsed));
            touch(&mut state.value);
        }
    }
}

impl DiagnosticRecorder {
    pub fn new(id: TaskId, spec: &TaskSpec) -> Self {
        let now = now_ms();
        let instant = Instant::now();
        let max_retries = match &spec.protocol {
            ProtocolSpec::Http { options, .. } => options.max_retries.unwrap_or(2),
            _ => 0,
        };
        let limit = match &spec.options.download_limit {
            RateLimit::BytesPerSecond(value) => Some(value.get()),
            _ => None,
        };
        let proxy_mode = match &spec.options.proxy {
            ProxyChoice::Inherit => "inherit",
            ProxyChoice::Direct => "direct",
            ProxyChoice::Custom(_) => "task_custom",
            ProxyChoice::Profile(_) => "profile",
        };
        Self {
            state: Mutex::new(RecorderState {
                value: TaskDiagnostics {
                    task_id: id,
                    revision: 1,
                    started_at_ms: now,
                    updated_at_ms: now,
                    finished_at_ms: None,
                    stage: DiagnosticStage::Queued,
                    stage_started_at_ms: now,
                    attempt: 0,
                    retry_count: 0,
                    max_retries,
                    active_connections: 0,
                    peak_active_connections: 0,
                    http_status: None,
                    last_data_at_ms: None,
                    limit_bytes_per_sec: limit,
                    proxy_mode: proxy_mode.into(),
                    metrics: DiagnosticMetrics::default(),
                    samples: Vec::new(),
                    events: vec![DiagnosticEvent {
                        at_ms: now,
                        stage: DiagnosticStage::Queued,
                        attempt: 0,
                        message: "任务已进入调度队列".into(),
                        request: None,
                    }],
                    findings: Vec::new(),
                    last_error: None,
                },
                created: instant,
                active: Vec::new(),
                next_timing_id: 0,
                elapsed: [Duration::ZERO; 7],
                speed_at: instant,
                speed_bytes: 0,
                smoothed_speed: 0.0,
                statuses: Vec::new(),
                endpoint_sampled: false,
                https_request: matches!(&spec.protocol, ProtocolSpec::Http { url, .. }
                    if reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https")),
                body_started: false,
                body_finished: false,
                received_at_request_start: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RecorderState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn set_proxy_mode(&self, mode: &str) {
        let mut state = self.lock();
        state.value.proxy_mode = mode.to_owned();
        touch(&mut state.value);
    }

    /// The coordinator reports actual concurrent requests, not configured slots.
    pub(crate) fn set_active_connections(&self, connections: u16) {
        let mut state = self.lock();
        state.value.active_connections = connections;
        state.value.peak_active_connections = state.value.peak_active_connections.max(connections);
        touch(&mut state.value);
    }

    /// Parallel requests share one recorder and transfer clock. Per-segment
    /// events must not reset another response's body counters or current stage.
    pub(crate) fn segment_event(
        &self,
        index: usize,
        phase: RequestPhase,
        outcome: RequestOutcome,
        http_status: Option<u16>,
        message: &str,
    ) {
        let mut state = self.lock();
        let status = if matches!(phase, RequestPhase::ServerResponse | RequestPhase::ResponseBody | RequestPhase::ResponseValidation) {
            http_status
        } else {
            None
        };
        if phase == RequestPhase::ServerResponse {
            if let Some(status) = status {
                state.value.http_status = Some(status);
                if !state.statuses.contains(&status) && state.statuses.len() < 16 {
                    state.statuses.push(status);
                }
            }
        }
        request_event(
            &mut state.value,
            phase,
            outcome,
            status,
            format!("分段 {}：{}", index.saturating_add(1), redact_error_urls(message)),
        );
    }

    pub fn snapshot(&self) -> TaskDiagnostics {
        let state = self.lock();
        let mut value = state.value.clone();
        if value.finished_at_ms.is_none() {
            value.updated_at_ms = now_ms();
            if value.stage == DiagnosticStage::Queued {
                value.metrics.queue_ms = millis(state.created.elapsed());
            }
            let mut elapsed = state.elapsed;
            for timer in &state.active {
                let index = timer.kind as usize;
                elapsed[index] = elapsed[index].saturating_add(timer.since.elapsed());
                set_timing(&mut value.metrics, timer.kind, millis(elapsed[index]));
            }
            // A stalled read must not continue to display an old nonzero speed.
            if value.stage == DiagnosticStage::Downloading
                && value
                    .last_data_at_ms
                    .is_some_and(|last| value.updated_at_ms.saturating_sub(last) >= 1_000)
                && state
                    .active
                    .iter()
                    .any(|timer| matches!(timer.kind, TimingKind::NetworkWait))
            {
                value.metrics.current_bytes_per_sec = 0;
            }
        }
        update_average(&mut value.metrics);
        value.findings = findings(&value, &state.statuses);
        value
    }

    pub(crate) fn begin_attempt(&self, attempt: u32) {
        let mut state = self.lock();
        if state.value.stage == DiagnosticStage::Queued {
            state.value.metrics.queue_ms = millis(state.created.elapsed());
        }
        state.value.attempt = attempt;
        state.value.retry_count = attempt.saturating_sub(1);
        state.value.http_status = None;
        // A previous failed attempt remains in the event history; it must not
        // appear as the current error while a new request is progressing.
        state.value.last_error = None;
        state.value.metrics.completed_bytes = 0;
        state.value.metrics.current_bytes_per_sec = 0;
        state.value.active_connections = 0;
        state.speed_at = Instant::now();
        state.speed_bytes = state.value.metrics.transferred_bytes;
        state.smoothed_speed = 0.0;
        state.endpoint_sampled = false;
        state.body_started = false;
        state.body_finished = false;
        state.received_at_request_start = state.value.metrics.received_bytes;
        set_stage(&mut state.value, DiagnosticStage::Requesting);
        event(&mut state.value, format!("开始第 {attempt} 轮下载请求"));
    }

    /// One retry attempt may fetch several bounded 206 responses. Reset the
    /// observable response state before every send, not just before each retry.
    pub(crate) fn waiting_for_response(&self) {
        let mut state = self.lock();
        state.value.http_status = None;
        state.value.active_connections = 0;
        state.body_started = false;
        state.body_finished = false;
        state.received_at_request_start = state.value.metrics.received_bytes;
        set_stage(&mut state.value, DiagnosticStage::Requesting);
        request_event(
            &mut state.value,
            RequestPhase::Request,
            RequestOutcome::Started,
            None,
            "开始建立连接并等待下载服务器响应；DNS/TCP/TLS 未单独计时".into(),
        );
        let (outcome, message) = if state.value.proxy_mode == "direct" {
            (
                RequestOutcome::NotApplicable,
                "本轮为应用层直连，不使用代理 CONNECT 隧道",
            )
        } else if !state.https_request {
            (
                RequestOutcome::Unobserved,
                "起始地址为 HTTP，可能无需 CONNECT；是否因后续重定向使用隧道及原始状态码未单独采集",
            )
        } else if matches!(state.value.proxy_mode.as_str(), "system" | "inherit") {
            (
                RequestOutcome::Unobserved,
                "系统自动代理是否实际使用 CONNECT 及其原始状态码未单独采集",
            )
        } else {
            (
                RequestOutcome::Unobserved,
                "代理 CONNECT 原始响应未单独采集，当前没有可报告的隧道状态码",
            )
        };
        request_event(
            &mut state.value,
            RequestPhase::ProxyConnect,
            outcome,
            None,
            message.into(),
        );
        request_event(
            &mut state.value,
            RequestPhase::TlsHandshake,
            RequestOutcome::Unobserved,
            None,
            "本次请求的 TLS 状态尚未独立确认；后续仅依据实际响应或底层握手错误记录结果".into(),
        );
    }

    pub(crate) fn response(&self, status: u16, secure_response: bool) {
        let mut state = self.lock();
        state.value.http_status = Some(status);
        state.value.active_connections = 1;
        state.value.peak_active_connections = state.value.peak_active_connections.max(1);
        if !state.statuses.contains(&status) && state.statuses.len() < 16 {
            state.statuses.push(status);
        }
        if secure_response {
            if matches!(
                state.value.proxy_mode.as_str(),
                "custom" | "global_custom" | "task_custom"
            ) {
                request_event(
                    &mut state.value,
                    RequestPhase::ProxyConnect,
                    RequestOutcome::Confirmed,
                    None,
                    "收到 HTTPS 下载响应，据此确认代理隧道通过；CONNECT 原始状态码未采集".into(),
                );
            }
            request_event(
                &mut state.value,
                RequestPhase::TlsHandshake,
                RequestOutcome::Confirmed,
                None,
                "下载服务器 HTTPS 连接可用（由收到响应头确认，握手完成时间未单独采集）".into(),
            );
        }
        request_event(
            &mut state.value,
            RequestPhase::ServerResponse,
            RequestOutcome::Received,
            Some(status),
            format!("下载服务器返回 HTTP {status}，已收到响应头，开始核对下载响应"),
        );
    }

    pub(crate) fn stage(&self, stage: DiagnosticStage, message: &str) {
        let mut state = self.lock();
        if state.value.stage == DiagnosticStage::Queued && stage != DiagnosticStage::Queued {
            state.value.metrics.queue_ms = millis(state.created.elapsed());
        }
        set_stage(&mut state.value, stage);
        if stage == DiagnosticStage::Downloading {
            // Request/queue/setup time is not part of the transfer speed.
            state.speed_at = Instant::now();
            state.speed_bytes = state.value.metrics.transferred_bytes;
            state.value.active_connections = 1;
            state.value.peak_active_connections = state.value.peak_active_connections.max(1);
        }
        if !matches!(stage, DiagnosticStage::Downloading) {
            state.value.metrics.current_bytes_per_sec = 0;
        }
        if matches!(stage, DiagnosticStage::Saving | DiagnosticStage::Verifying) {
            state.value.active_connections = 0;
        }
        event(&mut state.value, message.into());
    }

    pub(crate) fn measure(self: &Arc<Self>, kind: TimingKind) -> TimingGuard {
        let mut state = self.lock();
        state.next_timing_id = state.next_timing_id.saturating_add(1);
        let id = state.next_timing_id;
        state.active.push(ActiveTiming {
            id,
            kind,
            since: Instant::now(),
        });
        TimingGuard {
            recorder: self.clone(),
            id,
        }
    }

    pub(crate) fn received(&self, bytes: u64) {
        let mut state = self.lock();
        state.value.metrics.received_bytes =
            state.value.metrics.received_bytes.saturating_add(bytes);
        state.value.last_data_at_ms = Some(now_ms());
        if bytes > 0 && !state.body_started {
            state.body_started = true;
            let status = state.value.http_status;
            request_event(
                &mut state.value,
                RequestPhase::ResponseBody,
                RequestOutcome::Started,
                status,
                "已收到首批响应体数据，开始读取并写入下载文件".into(),
            );
        }
        touch(&mut state.value);
    }

    pub(crate) fn body_finished(&self) {
        let mut state = self.lock();
        state.body_finished = true;
        let bytes = state
            .value
            .metrics
            .received_bytes
            .saturating_sub(state.received_at_request_start);
        let status = state.value.http_status;
        request_event(
            &mut state.value,
            RequestPhase::ResponseBody,
            RequestOutcome::Completed,
            status,
            format!("本次响应体读取结束，共接收 {bytes} 字节；文件长度、断点及完整性检查另行进行"),
        );
    }

    pub(crate) fn restored(&self, bytes: u64) {
        let mut state = self.lock();
        state.value.metrics.completed_bytes = bytes;
        event(
            &mut state.value,
            format!("已核对并复用 {bytes} 字节本地数据（不计入本轮网络流量）"),
        );
    }

    pub(crate) fn written(&self, bytes: u64) {
        let mut state = self.lock();
        state.value.metrics.completed_bytes =
            state.value.metrics.completed_bytes.saturating_add(bytes);
        state.value.metrics.transferred_bytes =
            state.value.metrics.transferred_bytes.saturating_add(bytes);
        touch(&mut state.value);
    }

    pub(crate) fn sample(&self, force: bool) {
        let mut state = self.lock();
        sample(&mut state, force);
    }

    pub(crate) fn attempt_failed(&self, error: &TaskError) {
        let mut state = self.lock();
        if !state.endpoint_sampled || state.speed_bytes != state.value.metrics.transferred_bytes {
            sample(&mut state, true);
        }
        state.value.active_connections = 0;
        record_request_failure(&mut state, error);
        state.value.last_error = Some(error.clone());
        let bytes = state.value.metrics.completed_bytes;
        let speed = state.value.metrics.last_bytes_per_sec;
        let detail = error
            .detail
            .as_deref()
            .map(redact_error_urls)
            .map(|value| value.chars().take(1_024).collect::<String>())
            .map(|value| format!("；详情：{value}"))
            .unwrap_or_default();
        event(
            &mut state.value,
            format!(
            "本次请求失败（{}阶段）：{}；已写入 {bytes} 字节，最近非零速度 {speed} 字节/秒{detail}",
            error_stage_name(error.stage), redact_error_urls(&error.message)
        ),
        );
    }

    pub(crate) fn retry_wait(&self, delay: Duration) {
        let mut state = self.lock();
        state.value.metrics.current_bytes_per_sec = 0;
        set_stage(&mut state.value, DiagnosticStage::RetryWait);
        event(
            &mut state.value,
            format!(
                "等待 {} 毫秒后重试；下次请求的响应结果单独记录",
                millis(delay)
            ),
        );
    }

    pub fn finish(&self, status: TaskStatus, error: Option<TaskError>) {
        let mut state = self.lock();
        if state.value.finished_at_ms.is_some() {
            return;
        }
        if state.value.attempt > 0 {
            if let Some(error) = &error {
                if state.value.last_error.is_none() {
                    record_request_failure(&mut state, error);
                }
            } else if matches!(status, TaskStatus::Paused | TaskStatus::Cancelled) {
                if state.value.http_status.is_none()
                    && state.value.stage == DiagnosticStage::Requesting
                {
                    request_event(&mut state.value, RequestPhase::ServerResponse, RequestOutcome::Interrupted, None,
                        "等待下载服务器响应期间已停止；本次尚未收到 HTTP 响应头，代理和握手未采集的部分仍未知".into());
                } else if state.value.http_status.is_some() && !state.body_finished {
                    let response_status = state.value.http_status;
                    request_event(
                        &mut state.value,
                        RequestPhase::ResponseBody,
                        RequestOutcome::Interrupted,
                        response_status,
                        "已收到下载服务器响应头，响应体读取完成前已停止".into(),
                    );
                }
            }
        }
        // Transfer completion / attempt failure already forces an endpoint.
        // Finalizing after a checksum or save must not replace it with zero.
        if !state.endpoint_sampled || state.speed_bytes != state.value.metrics.transferred_bytes {
            sample(&mut state, true);
        }
        if state.value.stage == DiagnosticStage::Queued {
            state.value.metrics.queue_ms = millis(state.created.elapsed());
        }
        // Usually every operation guard has already dropped. Draining also
        // makes snapshots stable if a caller finalizes after dropping a future.
        let active = std::mem::take(&mut state.active);
        for timer in active {
            let index = timer.kind as usize;
            state.elapsed[index] = state.elapsed[index].saturating_add(timer.since.elapsed());
            let elapsed = state.elapsed[index];
            set_timing(&mut state.value.metrics, timer.kind, millis(elapsed));
        }
        let (stage, message) = match status {
            TaskStatus::Completed => (DiagnosticStage::Completed, "下载及最终文件保存完成"),
            TaskStatus::Cancelled => (DiagnosticStage::Cancelled, "下载已取消"),
            TaskStatus::Paused => (DiagnosticStage::Paused, "下载已暂停，可靠进度已保存"),
            TaskStatus::Failed => (DiagnosticStage::Failed, "下载失败，已保留本次诊断记录"),
            _ => (DiagnosticStage::Interrupted, "下载过程已中断"),
        };
        state.value.last_error = error;
        state.value.active_connections = 0;
        state.value.metrics.current_bytes_per_sec = 0;
        update_average(&mut state.value.metrics);
        set_stage(&mut state.value, stage);
        state.value.finished_at_ms = Some(now_ms());
        event(&mut state.value, message.into());
    }
}

fn sample(state: &mut RecorderState, force: bool) {
    if state.value.attempt == 0 || state.value.metrics.completed_bytes == 0 {
        // Request failures and empty responses contain no measured body
        // throughput; a fabricated zero point would imply bandwidth evidence.
        return;
    }
    let elapsed = state.speed_at.elapsed();
    if !force && elapsed < Duration::from_millis(250) {
        return;
    }
    let delta = state
        .value
        .metrics
        .transferred_bytes
        .saturating_sub(state.speed_bytes);
    if force
        && delta == 0
        && elapsed < Duration::from_millis(250)
        && state
            .value
            .samples
            .last()
            .is_some_and(|last| last.attempt == state.value.attempt)
    {
        // EOF can follow a regular sample immediately. It provides no new
        // speed observation and must not erase that point with a false zero.
        // A real stalled-read zero already sampled for this attempt is kept.
        state.endpoint_sampled = true;
        return;
    }
    if delta > 0 {
        let raw = delta as f64 / elapsed.as_secs_f64().max(0.001);
        state.smoothed_speed = if state.smoothed_speed > 0.0 {
            state.smoothed_speed * 0.5 + raw * 0.5
        } else {
            raw
        };
        let speed = state.smoothed_speed as u64;
        state.value.metrics.current_bytes_per_sec = speed;
        state.value.metrics.last_bytes_per_sec = speed;
        state.value.metrics.peak_bytes_per_sec = state.value.metrics.peak_bytes_per_sec.max(speed);
    } else {
        state.value.metrics.current_bytes_per_sec = 0;
        state.smoothed_speed = 0.0;
    }
    state.speed_at = Instant::now();
    state.speed_bytes = state.value.metrics.transferred_bytes;
    if force {
        state.endpoint_sampled = true;
    }
    let at = now_ms();
    let point = SpeedSample {
        at_ms: at,
        attempt: state.value.attempt,
        bytes_per_sec: state.value.metrics.current_bytes_per_sec,
        completed_bytes: state.value.metrics.completed_bytes,
    };
    let too_soon = state
        .value
        .samples
        .last()
        .is_some_and(|last| at.saturating_sub(last.at_ms) < 1_000);
    let same_attempt = state
        .value
        .samples
        .last()
        .is_some_and(|last| last.attempt == point.attempt);
    if too_soon && (!force || same_attempt) {
        if force && same_attempt {
            if let Some(last) = state.value.samples.last_mut() {
                *last = point;
            }
        }
    } else {
        // Normal samples are at most once per second. A forced endpoint for a
        // different attempt is retained even if that retry failed in < 1 s;
        // overwriting it would destroy the preceding attempt's evidence.
        if state.value.samples.len() >= MAX_SAMPLES {
            state.value.samples.remove(0);
        }
        state.value.samples.push(point);
    }
    touch(&mut state.value);
}

fn set_timing(metrics: &mut DiagnosticMetrics, kind: TimingKind, elapsed: u64) {
    let value = match kind {
        TimingKind::Request => &mut metrics.request_ms,
        TimingKind::NetworkWait => &mut metrics.network_wait_ms,
        TimingKind::Write => &mut metrics.write_ms,
        TimingKind::RateLimit => &mut metrics.rate_limit_ms,
        TimingKind::Save => &mut metrics.save_ms,
        TimingKind::Verify => &mut metrics.verify_ms,
        TimingKind::Transfer => &mut metrics.transfer_ms,
    };
    *value = elapsed;
}

fn update_average(metrics: &mut DiagnosticMetrics) {
    metrics.average_bytes_per_sec = if metrics.transferred_bytes == 0 {
        0
    } else {
        ((metrics.transferred_bytes as u128 * 1_000) / metrics.transfer_ms.max(1) as u128)
            .min(u64::MAX as u128) as u64
    };
}

fn set_stage(value: &mut TaskDiagnostics, stage: DiagnosticStage) {
    if value.stage != stage {
        value.stage = stage;
        value.stage_started_at_ms = now_ms();
    }
    touch(value);
}

fn touch(value: &mut TaskDiagnostics) {
    value.revision = value.revision.saturating_add(1);
    value.updated_at_ms = now_ms();
}

fn event(value: &mut TaskDiagnostics, message: String) {
    if value.events.len() >= MAX_EVENTS {
        value.events.remove(0);
    }
    value.events.push(DiagnosticEvent {
        at_ms: now_ms(),
        stage: value.stage,
        attempt: value.attempt,
        message,
        request: None,
    });
    touch(value);
}

fn request_event(
    value: &mut TaskDiagnostics,
    phase: RequestPhase,
    outcome: RequestOutcome,
    http_status: Option<u16>,
    message: String,
) {
    event(value, message);
    if let Some(event) = value.events.last_mut() {
        event.request = Some(RequestEvent {
            phase,
            outcome,
            http_status,
        });
    }
}

fn record_request_failure(state: &mut RecorderState, error: &TaskError) {
    if state.value.http_status.is_none() && error.stage == TaskErrorStage::Connecting {
        if is_tls_handshake_eof(error) {
            request_event(&mut state.value, RequestPhase::TlsHandshake, RequestOutcome::Failed, None,
                "TLS 握手中断：握手完成前连接已关闭；与代理还是下载服务器的哪一段握手尚未单独区分，不能据此补记 CONNECT 200".into());
        } else {
            request_event(
                &mut state.value,
                RequestPhase::Request,
                RequestOutcome::Failed,
                None,
                "建立连接或等待响应时失败；DNS、TCP、代理隧道及 TLS 的具体中断位置未单独确认"
                    .into(),
            );
        }
        request_event(
            &mut state.value,
            RequestPhase::ServerResponse,
            RequestOutcome::Interrupted,
            None,
            "本次未收到下载服务器的 HTTP 响应头，没有可报告的下载响应状态码".into(),
        );
    } else if let Some(status) = state.value.http_status {
        if error.stage == TaskErrorStage::Downloading {
            request_event(&mut state.value, RequestPhase::ResponseBody, RequestOutcome::Failed, Some(status),
                format!("下载服务器已返回 HTTP {status}，随后响应体读取或数据范围检查失败；详细原因见失败记录"));
        } else if error.stage == TaskErrorStage::Restoring {
            request_event(&mut state.value, RequestPhase::ResponseValidation, RequestOutcome::Failed, Some(status),
                format!("下载服务器已返回 HTTP {status}，但续传响应核验未通过，未将该响应追加为有效数据"));
        }
    }
}

fn is_tls_handshake_eof(error: &TaskError) -> bool {
    error.detail.as_deref().is_some_and(|detail| {
        detail
            .to_ascii_lowercase()
            .contains("unexpected eof during handshake")
    })
}

fn findings(value: &TaskDiagnostics, statuses: &[u16]) -> Vec<DiagnosticFinding> {
    let mut output = Vec::new();
    let mut add = |certainty, code: &str, title: &str, evidence: String, suggestion: &str| {
        output.push(DiagnosticFinding {
            certainty,
            code: code.into(),
            title: title.into(),
            evidence,
            suggestion: suggestion.into(),
        });
    };
    if let Some(limit) = value.limit_bytes_per_sec {
        add(
            FindingCertainty::Confirmed,
            "configured_rate_limit",
            "任务设置了下载限速",
            format!(
                "任务上限为 {limit} 字节/秒；主动限速等待 {} 毫秒",
                value.metrics.rate_limit_ms
            ),
            "需要更高速度时，可在任务选项中提高或取消限速。",
        );
    }
    for status in statuses
        .iter()
        .copied()
        .filter(|status| !matches!(status, 200 | 206))
    {
        add(
            FindingCertainty::Confirmed,
            if status == 403 {
                "http_403"
            } else if status == 429 {
                "http_429"
            } else {
                "http_status"
            },
            if status == 403 {
                "服务器拒绝访问"
            } else if status == 429 {
                "服务器返回请求过多"
            } else {
                "服务器返回了非完整下载响应"
            },
            format!("至少一次请求收到 HTTP {status}；最终响应状态可能已因重试改变"),
            if status == 403 {
                "在任务选项的高级设置中填写或检查来源网页（Referer）；若仍失败，检查登录信息、链接有效期及站点访问规则。403 本身不能确定具体原因。"
            } else if status == 429 {
                "减少请求频率，等待后再重试；这不等于已证明服务器限制传输带宽。"
            } else {
                "查看响应状态和重试记录，确认链接有效且允许下载。"
            },
        );
    }
    if let Some(error) = &value.last_error {
        let (code, title, suggestion) = match error.code {
            TaskErrorCode::Storage => (
                "storage_error",
                "文件读写或保存失败",
                "检查目录权限、磁盘空间及同名文件策略。",
            ),
            TaskErrorCode::Integrity => (
                "integrity_error",
                "文件完整性未通过",
                "确认预期校验值与文件版本一致，然后重新下载。",
            ),
            TaskErrorCode::Timeout => (
                "request_timeout",
                "请求或读取发生超时",
                "查看失败阶段及重试过程，尝试稍后重试或检查连接。",
            ),
            TaskErrorCode::Network if error.stage == TaskErrorStage::Connecting && is_tls_handshake_eof(error) => (
                "tls_handshake_interrupted",
                "TLS 握手中断，未收到下载服务器响应",
                "查看时间线中的 TLS 和代理 CONNECT 记录；未采集的隧道状态不能补记为 200。结合代理日志核对出口、规则和连接中断原因。",
            ),
            TaskErrorCode::Network => (
                "network_error",
                "HTTP 请求出现网络错误",
                "展开底层错误详情；当前证据不足以定位到服务器或本机网络。",
            ),
            TaskErrorCode::Protocol => (
                "protocol_error",
                "HTTP 响应不符合下载要求",
                "检查响应状态和下载地址。",
            ),
            TaskErrorCode::HttpForbidden => (
                "http_access_denied",
                "下载请求被站点拒绝",
                "打开任务选项的高级设置，填写或检查来源网页（Referer）。需要登录时再检查 Cookie 或 Authorization；不要仅反复重试。",
            ),
            _ => ("task_error", "下载过程发生错误", "查看失败阶段及错误详情。"),
        };
        let stage = error_stage_name(error.stage);
        add(
            FindingCertainty::Confirmed,
            code,
            title,
            format!("{stage}阶段：{}", error.message),
            suggestion,
        );
    }
    let measured = value
        .metrics
        .network_wait_ms
        .saturating_add(value.metrics.write_ms)
        .saturating_add(value.metrics.rate_limit_ms);
    // Parallel worker timings overlap. Their cumulative ratios cannot identify
    // a wall-clock bottleneck, even when one category dominates the sum.
    if value.peak_active_connections <= 1 && measured >= 1_000 {
        if value.metrics.network_wait_ms.saturating_mul(100) / measured >= 70 {
            add(
                FindingCertainty::Suspected,
                "network_wait_dominant",
                "网络读取耗时占比较高",
                format!(
                    "网络读取等待 {} 毫秒，占已测传输操作约 {}%",
                    value.metrics.network_wait_ms,
                    value.metrics.network_wait_ms.saturating_mul(100) / measured
                ),
                "包含正常传输等待；请结合实际吞吐判断速度，不能单凭占比认定时间被浪费或服务器限速。",
            );
        }
        if value.metrics.write_ms.saturating_mul(100) / measured >= 50 {
            add(
                FindingCertainty::Suspected,
                "write_wait_dominant",
                "文件写入耗时占比较高",
                format!(
                    "文件写入等待 {} 毫秒，占已测传输操作约 {}%",
                    value.metrics.write_ms,
                    value.metrics.write_ms.saturating_mul(100) / measured
                ),
                "可尝试其他保存磁盘，并观察磁盘忙碌情况；异步写入计时也包含线程调度等待。",
            );
        }
    }
    add(
        FindingCertainty::Unknown,
        "connection_breakdown_unavailable",
        "尚不能细分连接瓶颈",
        format!(
            "请求发送至响应头接收累计 {} 毫秒；未单独采集 DNS、TCP、TLS 或首字节耗时",
            value.metrics.request_ms
        ),
        "请求耗时包含上述多个阶段，不应将其直接标记为 TCP 连接或服务器响应耗时。",
    );
    if value.metrics.received_bytes == 0 {
        add(
            FindingCertainty::Unknown,
            "no_transfer_data",
            "尚无传输速度证据",
            "尚未收到响应体数据，平均速度和峰值不能用于判断下载带宽".into(),
            "先查看请求阶段、HTTP 状态及错误记录。",
        );
    }
    output
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn error_stage_name(stage: TaskErrorStage) -> &'static str {
    match stage {
        TaskErrorStage::Preparing => "准备",
        TaskErrorStage::Connecting => "请求发送或响应头接收",
        TaskErrorStage::Downloading => "传输",
        TaskErrorStage::Writing => "文件写入或保存",
        TaskErrorStage::Verifying => "校验",
        TaskErrorStage::Restoring => "恢复",
        TaskErrorStage::Seeding => "做种",
    }
}

fn now_ms() -> u64 {
    millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

/// Error sources can contain a URL even after reqwest's outer URL is removed.
/// Hide complete URL tokens (including query strings and proxy credentials).
pub(crate) fn redact_error_urls(message: &str) -> String {
    let mut remaining = message;
    let mut output = String::new();
    loop {
        let lower = remaining.to_ascii_lowercase();
        let start = [
            "https://",
            "http://",
            "socks5://",
            "socks5h://",
            "socks4://",
        ]
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min();
        let Some(start) = start else {
            output.push_str(remaining);
            break;
        };
        output.push_str(&remaining[..start]);
        let token = &remaining[start..];
        let end = token
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '<' | '>')
            })
            .unwrap_or(token.len());
        output.push_str("[链接已隐藏]");
        remaining = &token[end..];
    }
    output.chars().take(2_048).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder() -> DiagnosticRecorder {
        let spec: TaskSpec = serde_json::from_value(serde_json::json!({
            "target": { "directory": "C:\\Downloads" },
            "protocol": { "type": "http", "url": "https://example.com/file" },
            "options": { "proxy": { "type": "custom", "value": "http://127.0.0.1:7890/" } }
        }))
        .unwrap();
        let recorder = DiagnosticRecorder::new(TaskId::new("timeline-fixture"), &spec);
        recorder.set_proxy_mode("task_custom");
        recorder
    }

    fn failure(stage: TaskErrorStage, detail: &str) -> TaskError {
        TaskError {
            code: TaskErrorCode::Network,
            stage,
            message: "网络请求失败".into(),
            detail: Some(detail.into()),
            retryable: true,
        }
    }

    #[test]
    fn handshake_failure_has_no_fabricated_http_or_connect_status() {
        let recorder = recorder();
        recorder.begin_attempt(1);
        recorder.waiting_for_response();
        recorder.attempt_failed(&failure(
            TaskErrorStage::Connecting,
            "unexpected EOF during handshake",
        ));
        let report = recorder.snapshot();
        assert_eq!(report.http_status, None);
        assert!(report
            .events
            .iter()
            .filter_map(|event| event.request.as_ref())
            .all(|request| request.http_status.is_none()));
        assert!(report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase == RequestPhase::TlsHandshake
                && request.outcome == RequestOutcome::Failed)));
        assert!(report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase == RequestPhase::ServerResponse
                && request.outcome == RequestOutcome::Interrupted)));
        assert!(!report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase == RequestPhase::ProxyConnect
                && request.outcome == RequestOutcome::Confirmed)));
    }

    #[test]
    fn response_then_body_failure_retains_the_observed_server_status() {
        let recorder = recorder();
        recorder.begin_attempt(1);
        recorder.waiting_for_response();
        recorder.response(200, true);
        recorder.received(10);
        recorder.written(10);
        recorder.attempt_failed(&failure(TaskErrorStage::Downloading, "connection reset"));
        let report = recorder.snapshot();
        assert_eq!(report.http_status, Some(200));
        assert!(report
            .events
            .iter()
            .any(|event| event
                .request
                .as_ref()
                .is_some_and(|request| request.phase == RequestPhase::ResponseBody
                    && request.outcome == RequestOutcome::Failed
                    && request.http_status == Some(200))));
        assert!(report
            .events
            .iter()
            .any(|event| event
                .request
                .as_ref()
                .is_some_and(|request| request.phase == RequestPhase::ProxyConnect
                    && request.outcome == RequestOutcome::Confirmed
                    && request.http_status.is_none())));
        assert!(!report.events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase == RequestPhase::ServerResponse
                && request.outcome == RequestOutcome::Interrupted)));
    }

    #[test]
    fn each_response_and_retry_resets_current_network_evidence() {
        let recorder = recorder();
        recorder.begin_attempt(1);
        recorder.waiting_for_response();
        recorder.response(206, true);
        recorder.received(10);
        recorder.body_finished();
        // A server can cap each range, requiring another send in the same attempt.
        recorder.waiting_for_response();
        assert_eq!(recorder.snapshot().http_status, None);
        recorder.response(206, true);
        recorder.received(5);
        recorder.body_finished();
        let report = recorder.snapshot();
        let bodies: Vec<_> = report
            .events
            .iter()
            .filter(|event| {
                event.request.as_ref().is_some_and(|request| {
                    request.phase == RequestPhase::ResponseBody
                        && request.outcome == RequestOutcome::Completed
                })
            })
            .collect();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].message.contains("10 字节"));
        assert!(bodies[1].message.contains("5 字节"));
        recorder.begin_attempt(2);
        recorder.waiting_for_response();
        recorder.attempt_failed(&failure(TaskErrorStage::Connecting, "connection refused"));
        let report = recorder.snapshot();
        assert_eq!(report.http_status, None);
        assert!(report
            .events
            .iter()
            .filter(|event| event.attempt == 2)
            .filter_map(|event| event.request.as_ref())
            .all(|request| request.http_status.is_none()
                && !(request.phase == RequestPhase::TlsHandshake
                    && request.outcome == RequestOutcome::Failed)));
    }

    #[test]
    fn pausing_before_headers_and_old_event_json_stay_explicit() {
        let recorder = recorder();
        recorder.begin_attempt(1);
        recorder.waiting_for_response();
        recorder.finish(TaskStatus::Paused, None);
        assert!(recorder.snapshot().events.iter().any(|event| event
            .request
            .as_ref()
            .is_some_and(|request| request.phase == RequestPhase::ServerResponse
                && request.outcome == RequestOutcome::Interrupted)));
        let event: DiagnosticEvent = serde_json::from_value(serde_json::json!({
            "atMs": 1, "stage": "requesting", "attempt": 1, "message": "收到 HTTP 200 响应头"
        }))
        .unwrap();
        assert!(event.request.is_none());
    }

    #[test]
    fn parallel_events_keep_shared_progress_and_peak_connections() {
        let recorder = recorder();
        recorder.begin_attempt(1);
        recorder.stage(DiagnosticStage::Downloading, "正在并行下载");
        recorder.set_active_connections(4);
        recorder.received(128);
        recorder.written(128);
        recorder.segment_event(1, RequestPhase::ServerResponse, RequestOutcome::Received,
            Some(206), "区间响应已收到");
        recorder.set_active_connections(2);
        let report = recorder.snapshot();
        assert_eq!(report.stage, DiagnosticStage::Downloading);
        assert_eq!(report.metrics.completed_bytes, 128);
        assert_eq!(report.metrics.received_bytes, 128);
        assert_eq!(report.active_connections, 2);
        assert_eq!(report.peak_active_connections, 4);
        assert_eq!(report.http_status, Some(206));
        // Older persisted reports did not contain a peak connection count.
        let mut old = serde_json::to_value(&report).unwrap();
        old.as_object_mut().unwrap().remove("peakActiveConnections");
        let old: TaskDiagnostics = serde_json::from_value(old).unwrap();
        assert_eq!(old.peak_active_connections, 0);
    }

    #[test]
    fn overlapping_worker_waits_do_not_claim_a_wall_clock_bottleneck() {
        let recorder = recorder();
        {
            let mut state = recorder.lock();
            state.value.metrics.network_wait_ms = 9_900;
            state.value.metrics.write_ms = 100;
        }
        assert!(recorder.snapshot().findings.iter().any(|finding| finding.code == "network_wait_dominant"));
        recorder.set_active_connections(4);
        assert!(!recorder.snapshot().findings.iter().any(|finding|
            matches!(finding.code.as_str(), "network_wait_dominant" | "write_wait_dominant")));
    }
}
