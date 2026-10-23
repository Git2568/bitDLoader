export type RateLimit =
  | { type: "inherit" }
  | { type: "unlimited" }
  | { type: "bytes_per_second"; value: number };

export type ProxyChoice =
  | { type: "inherit" }
  | { type: "direct" }
  | { type: "profile"; value: string };

export type TaskStatus =
  | "queued" | "preparing" | "downloading" | "pausing" | "paused"
  | "verifying" | "completed" | "cancelling" | "cancelled" | "failed";

export interface HttpHeader { name: string; value: string }

export interface TaskError {
  code: string;
  stage: string;
  message: string;
  detail: string | null;
  retryable: boolean;
}

export interface TaskSpec {
  target: { directory: string; name: string | null };
  options: {
    priority: "low" | "normal" | "high";
    startPaused: boolean;
    downloadLimit: RateLimit;
    proxy: ProxyChoice;
    fileConflict: "rename" | "fail";
  };
  protocol:
    | { type: "http"; url: string; options: { maxConnections: number | null; headers: HttpHeader[]; maxRetries: number | null } }
    | { type: "bt"; source: { type: "magnet"; uri: string } | { type: "torrent_file"; path: string }; options: { selectedFiles: number[] | null; sequential: boolean; uploadLimit: RateLimit; seedPolicy: "inherit" | "stop_after_download" | "until_stopped" } };
  checksum: { algorithm: "md5" | "sha256"; expected: string } | null;
}

export interface TaskSnapshot {
  id: string;
  spec: TaskSpec;
  status: TaskStatus;
  progress: {
    totalBytes: number | null;
    completedBytes: number;
    downloadBytesPerSec: number;
    uploadBytesPerSec: number;
    etaSeconds: number | null;
  };
  protocol:
    | { type: "http"; activeConnections: number; rangeSupported: boolean | null }
    | { type: "bt"; metadataReady: boolean; connectedPeers: number; seeding: "inactive" | "seeding" | "paused" };
  lastError: TaskError | null;
  revision: number;
  createdAtMs: number;
  updatedAtMs: number;
}

export type DiagnosticStage =
  | "queued" | "requesting" | "downloading" | "retry_wait" | "saving"
  | "verifying" | "completed" | "failed" | "cancelled" | "interrupted";

export interface DiagnosticMetrics {
  completedBytes: number;
  receivedBytes: number;
  transferredBytes: number;
  currentBytesPerSec: number;
  lastBytesPerSec: number;
  averageBytesPerSec: number;
  peakBytesPerSec: number;
  queueMs: number;
  requestMs: number;
  networkWaitMs: number;
  writeMs: number;
  rateLimitMs: number;
  saveMs: number;
  verifyMs: number;
  transferMs: number;
}

export interface SpeedSample {
  atMs: number;
  attempt: number;
  bytesPerSec: number;
  completedBytes: number;
}

export interface DiagnosticEvent {
  atMs: number;
  stage: DiagnosticStage;
  attempt: number;
  message: string;
}

export interface DiagnosticFinding {
  certainty: "confirmed" | "suspected" | "unknown";
  code: string;
  title: string;
  evidence: string;
  suggestion: string;
}

export interface TaskDiagnostics {
  taskId: string;
  revision: number;
  startedAtMs: number;
  updatedAtMs: number;
  finishedAtMs: number | null;
  stage: DiagnosticStage;
  stageStartedAtMs: number;
  attempt: number;
  retryCount: number;
  maxRetries: number;
  activeConnections: number;
  httpStatus: number | null;
  lastDataAtMs: number | null;
  limitBytesPerSec: number | null;
  proxyMode: string;
  metrics: DiagnosticMetrics;
  samples: SpeedSample[];
  events: DiagnosticEvent[];
  findings: DiagnosticFinding[];
  lastError: TaskError | null;
}

export interface TaskPage { items: TaskSnapshot[]; total: number; offset: number; limit: number }
export interface ParsedDownloadInput { protocol: "http" | "bt"; url: string; suggestedName: string }
export interface DownloadDefaults { directory: string; maxRetries: number }

export interface GlobalProxySettings {
  mode: "system" | "direct" | "custom";
  address: string;
}

export const isTerminal = (status: TaskStatus) => ["completed", "cancelled", "failed"].includes(status);
export const isActive = (status: TaskStatus) => ["queued", "preparing", "downloading", "verifying", "pausing", "cancelling"].includes(status);

export function taskName(task: TaskSnapshot): string {
  if (task.spec.target.name) return task.spec.target.name;
  if (task.spec.protocol.type === "http") {
    try { return decodeURIComponent(new URL(task.spec.protocol.url).pathname.split("/").filter(Boolean).pop() || "未命名文件"); }
    catch { return "未命名文件"; }
  }
  return "BT 下载任务";
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  const index = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  return `${(bytes / 1024 ** index).toFixed(index === 0 ? 0 : 1)} ${units[index]}`;
}

export function formatEta(seconds: number | null): string {
  if (seconds === null || !Number.isFinite(seconds)) return "计算中";
  if (seconds < 60) return `${Math.max(1, Math.ceil(seconds))} 秒`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)} 分 ${Math.floor(seconds % 60)} 秒`;
  return `${Math.floor(seconds / 3600)} 小时 ${Math.floor((seconds % 3600) / 60)} 分`;
}
