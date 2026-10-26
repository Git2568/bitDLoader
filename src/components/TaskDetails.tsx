import { useEffect, useId, useRef, useState } from "react";
import { downloadApi, errorMessage } from "../lib/download-api";
import { formatBytes, isActive } from "../types/task";
import type { DiagnosticEvent, DiagnosticStage, RequestEvent, SpeedSample, TaskDiagnostics, TaskError, TaskSnapshot, TaskStatus } from "../types/task";
import "./TaskDetails.css";

export type TaskInfoTab = "overview" | "throughput" | "diagnostics" | "timeline";

const diagnosticTabs = ["throughput", "diagnostics", "timeline"] as const;

const stageLabels: Record<DiagnosticStage, string> = {
  queued: "排队", requesting: "请求与等待响应", downloading: "传输", retry_wait: "等待重试",
  saving: "保存文件", verifying: "完整性校验", completed: "已完成", failed: "失败",
  cancelled: "已取消", paused: "已暂停", interrupted: "过程记录中断",
};
const errorStageLabels: Record<string, string> = {
  preparing: "准备任务", connecting: "请求与等待响应", downloading: "传输", writing: "文件写入",
  verifying: "完整性校验", restoring: "恢复任务", seeding: "做种",
};
const certaintyLabels = { confirmed: "已确认", suspected: "疑似", unknown: "证据不足" };
const proxyLabels: Record<string, string> = {
  inherit: "使用程序全局代理（尚未解析）", system: "跟随系统代理", custom: "手动代理（旧记录）",
  global_custom: "全局手动代理", task_custom: "任务手动代理", direct: "无代理直连",
};
const requestPhaseLabels: Record<RequestEvent["phase"], string> = {
  request: "建立连接 / 请求", proxy_connect: "代理 CONNECT", tls_handshake: "TLS 握手",
  server_response: "下载服务器响应", response_body: "响应体传输", response_validation: "续传响应核验",
};
const requestOutcomeLabels: Record<RequestEvent["outcome"], string> = {
  started: "开始", received: "已响应", confirmed: "已确认通过", completed: "读取结束",
  failed: "失败", interrupted: "中断", unobserved: "未采集", not_applicable: "不适用",
};

function requestEvent(event: DiagnosticEvent): RequestEvent | null {
  if (event.request) return event.request;
  // This exact legacy message was emitted only for download response headers.
  const oldResponse = /^收到 HTTP ([1-5]\d{2}) 响应头$/.exec(event.message);
  return oldResponse ? { phase: "server_response", outcome: "received", httpStatus: Number(oldResponse[1]) } : null;
}

function latestRequestEvent(report: TaskDiagnostics, phase: RequestEvent["phase"]): RequestEvent | null {
  for (let index = report.events.length - 1; index >= 0; index -= 1) {
    const event = report.events[index];
    const request = requestEvent(event);
    if (event.attempt === report.attempt && request?.phase === phase) return request;
  }
  return null;
}

function requestBadge(request: RequestEvent): string {
  if (request.phase === "server_response") {
    if (request.httpStatus !== null) return `HTTP ${request.httpStatus}`;
    if (request.outcome === "interrupted") return "未收到响应";
  }
  const label = requestOutcomeLabels[request.outcome];
  return request.httpStatus === null ? label : `${label} · HTTP ${request.httpStatus}`;
}

function eventTone(event: DiagnosticEvent): string {
  const request = requestEvent(event);
  if (!request) return event.stage === "failed" || event.stage === "interrupted" || event.message.startsWith("本次请求失败") ? "failed" : "neutral";
  if (request.outcome === "failed" || request.outcome === "interrupted" || (request.httpStatus !== null && request.httpStatus >= 400)) return "failed";
  if (["confirmed", "completed", "received"].includes(request.outcome)) return "confirmed";
  return "neutral";
}

function connectionSummary(request: RequestEvent | null): string {
  if (!request) return "未单独记录";
  if (request.outcome === "confirmed") return request.phase === "proxy_connect"
    ? "由下载响应确认通过；原始状态码未采集" : "由 HTTPS 响应确认通过";
  return requestOutcomeLabels[request.outcome];
}

function duration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "未知";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)} 秒`;
  if (ms < 3_600_000) return `${Math.floor(ms / 60_000)} 分 ${Math.floor(ms % 60_000 / 1000)} 秒`;
  return `${Math.floor(ms / 3_600_000)} 时 ${Math.floor(ms % 3_600_000 / 60_000)} 分`;
}

function time(atMs: number): string {
  return new Date(atMs).toLocaleTimeString("zh-CN", { hour12: false });
}

function fullTime(atMs: number): string {
  return new Date(atMs).toLocaleString("zh-CN", { hour12: false });
}

function speed(bytes: number): string { return `${formatBytes(bytes)}/s`; }

function isSettled(report: TaskDiagnostics | null, status: TaskStatus): boolean {
  if (!report) return true;
  if (!isActive(status) && report.finishedAtMs !== null) return true;
  if (status === "paused") return report.stage === "interrupted" || report.finishedAtMs !== null;
  return report.stage === status && report.finishedAtMs !== null;
}

// Mounted only while the user views task information. Invocations are serialized,
// throttled, and discarded after unmount so a previous task cannot replace this one.
function useDiagnostics(task: TaskSnapshot) {
  const [report, setReport] = useState<TaskDiagnostics | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const taskRef = useRef(task);
  const reportRef = useRef<TaskDiagnostics | null>(null);
  const reloadRef = useRef<() => void>(() => {});
  const previousStatus = useRef(task.status);
  taskRef.current = task;

  useEffect(() => {
    let disposed = false;
    let inFlight = false;
    let pending = false;
    let lastRequestAt = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    reportRef.current = null;
    setReport(null);
    setLoading(true);
    setError("");

    function schedule() {
      if (disposed) return;
      if (inFlight) { pending = true; return; }
      if (timer !== undefined) return;
      timer = setTimeout(() => { timer = undefined; void load(); }, Math.max(0, 1000 - (Date.now() - lastRequestAt)));
    }

    async function load() {
      if (disposed || inFlight) return;
      inFlight = true;
      pending = false;
      lastRequestAt = Date.now();
      let result: TaskDiagnostics | null = null;
      let succeeded = false;
      let oldRound = false;
      let older = false;
      try {
        const value = await downloadApi.diagnostics(task.id);
        if (disposed) return;
        if (value && value.taskId !== task.id) throw new Error("过程记录与当前任务不匹配，请刷新。");
        result = value;
        succeeded = true;
        // A manual retry reuses the task ID but starts a new diagnostic round.
        oldRound = Boolean(value && isActive(taskRef.current.status) && value.finishedAtMs !== null && value.finishedAtMs <= taskRef.current.updatedAtMs);
        const previous = reportRef.current;
        older = Boolean(value && previous && (value.startedAtMs < previous.startedAtMs || (value.startedAtMs === previous.startedAtMs && value.revision < previous.revision)));
        if (!oldRound && !older) {
          reportRef.current = value;
          setReport(value);
        }
        setError("");
      } catch (cause) {
        if (!disposed) setError(errorMessage(cause));
      } finally {
        inFlight = false;
        if (!disposed) {
          setLoading(oldRound);
          // A terminal task event can arrive just before its final report is saved.
          // Keep fetching until that report reaches the matching terminal stage.
          if (pending || isActive(taskRef.current.status) || (succeeded && (oldRound || older || !isSettled(result, taskRef.current.status)))) schedule();
        }
      }
    }

    reloadRef.current = schedule;
    schedule();
    return () => {
      disposed = true;
      reloadRef.current = () => {};
      if (timer !== undefined) clearTimeout(timer);
    };
  }, [task.id]);

  useEffect(() => {
    if (isActive(task.status) && !isActive(previousStatus.current)) {
      reportRef.current = null;
      setReport(null);
      setLoading(true);
    }
    previousStatus.current = task.status;
    reloadRef.current();
  }, [task.id, task.revision, task.status]);

  return { report, loading, error, refresh: () => reloadRef.current() };
}

function SpeedChart({ samples }: { samples: SpeedSample[] }) {
  const titleId = useId();
  const descriptionId = useId();
  const points = samples.filter((sample) => Number.isFinite(sample.atMs) && Number.isFinite(sample.bytesPerSec) && sample.bytesPerSec >= 0).slice(-300);
  if (points.length === 0) return <p className="diagnostic-note">尚未采样速度，开始传输后会显示实测曲线。</p>;
  const start = points[0].atMs;
  const end = points[points.length - 1].atMs;
  const peak = Math.max(...points.map((sample) => sample.bytesPerSec));
  const groups: SpeedSample[][] = [];
  for (const point of points) {
    const previous = groups[groups.length - 1];
    if (previous?.[previous.length - 1].attempt === point.attempt) previous.push(point);
    else groups.push([point]);
  }
  const x = (point: SpeedSample) => end === start ? 300 : 8 + (point.atMs - start) / (end - start) * 584;
  const y = (point: SpeedSample) => 116 - point.bytesPerSec / Math.max(1, peak) * 108;
  return <figure className="diagnostic-chart">
    <figcaption><span>近期速度 · 应用吞吐</span><span>最近 {points.length} 个采样点</span></figcaption>
    <div className="diagnostic-chart-plot">
      <div className="diagnostic-chart-axis"><span>{speed(peak)}</span><span>0 B/s</span></div>
      <svg viewBox="0 0 600 124" preserveAspectRatio="none" role="img" aria-labelledby={`${titleId} ${descriptionId}`}>
        <title id={titleId}>下载速度随时间变化</title>
        <desc id={descriptionId}>{`横轴为采样时间，从 ${time(start)} 到 ${time(end)}；纵轴为每秒字节数，最高 ${speed(peak)}。共有 ${points.length} 个实测点，不同请求尝试之间不连线。`}</desc>
        {[8, 62, 116].map((line) => <line key={line} x1="8" x2="592" y1={line} y2={line} className="diagnostic-chart-grid" />)}
        {groups.map((group, index) => group.length > 1
          ? <polyline key={index} points={group.map((point) => `${x(point)},${y(point)}`).join(" ")} className="diagnostic-chart-line" vectorEffect="non-scaling-stroke" />
          : <circle key={index} cx={x(group[0])} cy={y(group[0])} r="2.5" className="diagnostic-chart-point" />)}
      </svg>
    </div>
    <div className="diagnostic-chart-times"><span>{time(start)}</span><span>时间 → {time(end)}</span></div>
    <p className="diagnostic-note"><span className="diagnostic-chart-key" />实测应用吞吐，包含网络、文件写入、限速及检查点等待；不同请求尝试之间断开。</p>
  </figure>;
}

function ErrorDetails({ error }: { error: TaskError | null }) {
  if (!error) return null;
  return <section className="diagnostic-failure" aria-label="失败记录">
    <h4>失败阶段：{errorStageLabels[error.stage] || error.stage}</h4>
    <p>{error.message}<span className="diagnostic-error-code">{error.code}</span></p>
    {error.detail ? <pre aria-label="底层错误详情">{error.detail}</pre> : <p className="diagnostic-note">未记录更多底层错误详情。</p>}
  </section>;
}

function RecordStatus({ report, loading, error, refresh }: {
  report: TaskDiagnostics | null;
  loading: boolean;
  error: string;
  refresh: () => void;
}) {
  return <div className="diagnostic-record-state">
    <div className="diagnostic-toolbar"><span>{loading ? "正在读取本轮过程记录…" : report ? `本轮开始于 ${fullTime(report.startedAtMs)}` : error ? "过程记录读取失败" : "此任务暂无过程记录"}</span><button type="button" onClick={refresh}>刷新记录</button></div>
    {error && <p className="diagnostic-load-error" role="alert">无法读取最新过程记录：{error} <button type="button" onClick={refresh}>重试</button></p>}
    {!report && !loading && !error && <p className="diagnostic-note">旧任务可能没有过程记录。重新下载后会记录本轮过程。</p>}
  </div>;
}

function StorageNote() {
  return <p className="diagnostic-note diagnostic-storage-note">本轮过程记录保存在本机；最多保留最近 300 个速度采样与 100 条事件。手动重试会开始新一轮记录。</p>;
}

function DiagnosticPanel({ task, tab, idPrefix }: { task: TaskSnapshot; tab: TaskInfoTab; idPrefix: string }) {
  const { report, loading, error, refresh } = useDiagnostics(task);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!isActive(task.status)) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [task.status]);

  const clock = report ? report.finishedAtMs ?? (isActive(task.status) ? Math.max(now, report.updatedAtMs) : report.updatedAtMs) : now;
  const metrics = report?.metrics;
  const hasTransferData = Boolean(metrics && metrics.receivedBytes > 0 && metrics.transferredBytes > 0);
  const lastError = report?.lastError ?? task.lastError;
  const tunnel = report ? latestRequestEvent(report, "proxy_connect") : null;
  const tls = report ? latestRequestEvent(report, "tls_handshake") : null;
  const peakActiveConnections = report ? report.peakActiveConnections ?? report.activeConnections : 0;
  const timings = metrics ? [
    ["排队", metrics.queueMs], ["请求 / 等响应", metrics.requestMs], ["网络读取等待", metrics.networkWaitMs],
    ["文件写入", metrics.writeMs], ["限速等待", metrics.rateLimitMs], ["文件保存", metrics.saveMs],
    ["完整性校验", metrics.verifyMs], ["传输期总耗时", metrics.transferMs],
  ] as const : [];

  return <>
    <section id={`${idPrefix}-panel-throughput`} className="task-info-panel diagnostic-panel" role="tabpanel" aria-labelledby={`${idPrefix}-tab-throughput`} tabIndex={0} hidden={tab !== "throughput"}>
      <RecordStatus report={report} loading={loading} error={error} refresh={refresh} />
      {report && metrics && <>
        <section className="diagnostic-section diagnostic-primary-section" aria-label="速度与传输统计">
          <h4>速度与流量</h4>
          <dl className="diagnostic-facts">
            <div><dt>当前应用吞吐</dt><dd>{hasTransferData ? speed(metrics.currentBytesPerSec) : "尚无传输数据"}</dd></div>
            <div><dt>平均应用吞吐</dt><dd>{hasTransferData ? speed(metrics.averageBytesPerSec) : "尚无传输数据"}</dd></div>
            <div><dt>峰值应用吞吐</dt><dd>{hasTransferData ? speed(metrics.peakBytesPerSec) : "暂无采样"}</dd></div>
            <div><dt>最后非零吞吐</dt><dd>{hasTransferData && metrics.lastBytesPerSec > 0 ? speed(metrics.lastBytesPerSec) : "尚无非零采样"}</dd></div>
            <div><dt>当前有效进度</dt><dd>{formatBytes(metrics.completedBytes)}</dd></div>
            <div><dt>累计接收（含重试）</dt><dd>{formatBytes(metrics.receivedBytes)}</dd></div>
            <div><dt>累计写入（含重试）</dt><dd>{formatBytes(metrics.transferredBytes)}</dd></div>
          </dl>
          <p className="diagnostic-note">吞吐按 B/s、KiB/s 等单位显示。平均值包含传输期的网络、写入、限速与检查点等待，不含排队、初始请求及重试退避。</p>
          <p className="diagnostic-note">文件进度包含复用的本地数据；速度与累计流量仅统计本轮新增传输，自动重试可能重复计入流量。累计接收指响应体字节，累计写入指成功写入的新增字节，均非网卡总流量。</p>
          <SpeedChart samples={hasTransferData ? report.samples : []} />
        </section>
        <StorageNote />
      </>}
    </section>

    <section id={`${idPrefix}-panel-diagnostics`} className="task-info-panel diagnostic-panel" role="tabpanel" aria-labelledby={`${idPrefix}-tab-diagnostics`} tabIndex={0} hidden={tab !== "diagnostics"}>
      <RecordStatus report={report} loading={loading} error={error} refresh={refresh} />
      {report && metrics && <>
        <dl className="diagnostic-facts">
          <div><dt>当前阶段</dt><dd>{stageLabels[report.stage]}</dd></div>
          <div><dt>{report.finishedAtMs === null ? "本阶段耗时" : "本轮总耗时"}</dt><dd>{duration(clock - (report.finishedAtMs === null ? report.stageStartedAtMs : report.startedAtMs))}</dd></div>
          <div><dt>下载服务器 HTTP</dt><dd>{report.httpStatus !== null ? `HTTP ${report.httpStatus}` : report.attempt === 0 ? "尚未发起请求" : report.finishedAtMs === null ? "等待响应" : "未收到响应"}</dd></div>
          <div><dt>代理 CONNECT</dt><dd>{connectionSummary(tunnel)}</dd></div>
          <div><dt>TLS 握手</dt><dd>{connectionSummary(tls)}</dd></div>
          <div><dt>请求尝试 / 自动重试</dt><dd>{report.attempt === 0 ? "尚未发起" : `第 ${report.attempt} 次`} · {report.retryCount} / {report.maxRetries} 次重试</dd></div>
          <div><dt>活动连接</dt><dd>{report.activeConnections}</dd></div>
          <div><dt>本轮峰值连接</dt><dd>{peakActiveConnections > 0 ? peakActiveConnections : report.attempt > 0 ? "未记录" : "尚未建立"}</dd></div>
          <div><dt>最后收到数据</dt><dd>{report.lastDataAtMs === null ? "尚未收到" : time(report.lastDataAtMs)}</dd></div>
          <div><dt>{report.finishedAtMs === null ? "距最后数据" : "结束时距最后数据"}</dt><dd>{report.lastDataAtMs === null ? "尚未收到数据" : duration(Math.max(0, clock - report.lastDataAtMs))}</dd></div>
          <div><dt>限速 / 本轮代理模式</dt><dd>{report.limitBytesPerSec === null ? "未限速" : speed(report.limitBytesPerSec)} / {proxyLabels[report.proxyMode] ?? report.proxyMode}</dd></div>
        </dl>

        <section className="diagnostic-section" aria-label="过程耗时">
          <h4>过程耗时</h4>
          <dl className="diagnostic-facts diagnostic-timings">{timings.map(([label, value]) => <div key={label}><dt>{label}</dt><dd>{duration(value)}</dd></div>)}</dl>
          <p className="diagnostic-note">耗时累计包含自动重试。请求耗时包含建立连接、发送请求和等待响应头；DNS、TCP、TLS 与首字节耗时未独立测量，当前为未知。各项用于观察过程，不应简单相加。</p>
          {peakActiveConnections > 1 && <p className="diagnostic-note">多连接耗时按各连接累计，存在重叠，不能视为总耗时占比。</p>}
        </section>

        <section className="diagnostic-section" aria-label="基础诊断">
          <h4>基础诊断</h4>
          {report.findings.length === 0 ? <p className="diagnostic-note">证据不足，暂不能判断速度瓶颈。</p> : <ul className="diagnostic-findings">{report.findings.map((finding, index) => <li key={`${finding.code}-${index}`}>
            <div><span className={`diagnostic-certainty ${finding.certainty}`}>{certaintyLabels[finding.certainty]}</span><strong>{finding.title}</strong></div>
            <p>{finding.evidence}</p>{finding.suggestion && <p className="diagnostic-suggestion">建议：{finding.suggestion}</p>}
          </li>)}</ul>}
        </section>
        <StorageNote />
      </>}
      <ErrorDetails error={lastError} />
    </section>

    <section id={`${idPrefix}-panel-timeline`} className="task-info-panel diagnostic-panel" role="tabpanel" aria-labelledby={`${idPrefix}-tab-timeline`} tabIndex={0} hidden={tab !== "timeline"}>
      <RecordStatus report={report} loading={loading} error={error} refresh={refresh} />
      {report && <>
        <section className="diagnostic-section diagnostic-primary-section diagnostic-timeline" aria-label="过程时间线">
          <h4>过程时间线（最近 {Math.min(report.events.length, 100)} 条）</h4>
          <p className="diagnostic-note">HTTP 状态区分下载响应与代理隧道；未采集的阶段保持未知。确认通过的握手事件以收到下载响应的时刻记录。</p>
          {report.events.length === 0 ? <p className="diagnostic-note">暂无过程事件。</p> : <ol>{report.events.slice(-100).map((event, index) => {
            const request = requestEvent(event);
            return <li key={`${event.atMs}-${index}`} className={`diagnostic-event-${eventTone(event)}`}>
              <time dateTime={new Date(event.atMs).toISOString()} title={fullTime(event.atMs)}>{time(event.atMs)}</time>
              <span className="diagnostic-event-stage">{request ? requestPhaseLabels[request.phase] : stageLabels[event.stage]}{event.attempt > 0 ? ` · 第 ${event.attempt} 次` : ""}</span>
              <span>{request && <span className={`diagnostic-event-result ${eventTone(event)}`}>{requestBadge(request)}</span>}</span>
              <span className="diagnostic-event-message">{event.message}</span>
            </li>;
          })}</ol>}
        </section>
        <StorageNote />
      </>}
    </section>
  </>;
}

export default function TaskDetails({ task, tab, idPrefix }: { task: TaskSnapshot; tab: TaskInfoTab; idPrefix: string }) {
  return <div className="task-diagnostics">
    {task.spec.protocol.type === "http" ? <DiagnosticPanel key={task.id} task={task} tab={tab} idPrefix={idPrefix} />
      : diagnosticTabs.map((key) => <section key={key} id={`${idPrefix}-panel-${key}`} className="task-info-panel diagnostic-panel" role="tabpanel" aria-labelledby={`${idPrefix}-tab-${key}`} tabIndex={0} hidden={tab !== key}>
        <p className="diagnostic-note">BT 下载引擎尚未接入，暂无下载过程与诊断记录。</p>
        {key === "diagnostics" && <ErrorDetails error={task.lastError} />}
      </section>)}
  </div>;
}
