import { useCallback, useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { listen } from "@tauri-apps/api/event";
import HttpTaskDialog from "./components/HttpTaskDialog";
import SettingsDialog from "./components/SettingsDialog";
import TaskInfoDialog from "./components/TaskInfoDialog";
import TaskContextMenu from "./components/TaskContextMenu";
import type { TaskAction, TaskMenuAnchor } from "./components/TaskContextMenu";
import TaskOptionsDialog from "./components/TaskOptionsDialog";
import DeleteTaskDialog from "./components/DeleteTaskDialog";
import ExportIncompleteDialog from "./components/ExportIncompleteDialog";
import HttpAccessHelp from "./components/HttpAccessHelp";
import ToolsPage from "./components/ToolsPage";
import DownloadQueueView from "./components/DownloadQueueView";
import Icon from "./components/Icon";
import { desktopAvailable, downloadApi, errorMessage } from "./lib/download-api";
import { useFontSize } from "./lib/ui-preferences";
import { canExportIncomplete, canPauseTask, canResumeTask, formatBytes, formatEta, isActive, taskName } from "./types/task";
import type { DownloadDefaults, DownloadQueue, ParsedDownloadInput, TaskSnapshot, TaskStatus } from "./types/task";
import "./App.css";

const PAGE_SIZE = 20;
const statusLabels: Record<TaskStatus, string> = {
  queued: "等待下载", preparing: "正在连接", downloading: "下载中", pausing: "正在暂停",
  paused: "已暂停", verifying: "正在校验", completed: "已完成", cancelling: "正在取消", cancelled: "已取消", failed: "下载失败",
};
const errorLabels: Record<string, string> = {
  invalid_input: "输入问题", network: "网络连接", timeout: "连接超时", protocol: "服务器响应",
  storage: "本地存储", integrity: "完整性校验", internal: "程序错误",
  http_forbidden: "访问被拒绝",
};

function TaskCard({ task, busy, menuOpen, onAction, onMenu, queuePosition }: {
  task: TaskSnapshot;
  busy: boolean;
  menuOpen: boolean;
  queuePosition?: number;
  onAction: (action: TaskAction, task: TaskSnapshot) => void;
  onMenu: (task: TaskSnapshot, anchor: TaskMenuAnchor, trigger: HTMLElement) => void;
}) {
  const progress = task.progress;
  const knownSize = progress.totalBytes !== null;
  const percentage = task.status === "completed" ? 100 : knownSize && progress.totalBytes! > 0 ? Math.min(100, progress.completedBytes / progress.totalBytes! * 100) : 0;
  const active = isActive(task.status);
  const downloading = task.status === "downloading";
  const protocol = task.spec.protocol;
  const source = protocol.type === "http" ? protocol.url : protocol.source.type === "magnet" ? protocol.source.uri : protocol.source.path;
  let host = protocol.type === "bt" && protocol.source.type === "magnet" ? "磁力链接" : source;
  if (protocol.type === "http") {
    try { host = new URL(source).hostname; } catch { /* Keep the supplied display label. */ }
  }
  return <article className={`task-card status-${task.status}`} aria-label={`${taskName(task)}，${statusLabels[task.status]}`} tabIndex={0}
    onContextMenu={(event) => { event.preventDefault(); event.stopPropagation(); onMenu(task, { x: event.clientX, y: event.clientY }, event.currentTarget); }}
    onKeyDown={(event) => {
      if (event.key !== "ContextMenu" && !(event.shiftKey && event.key === "F10")) return;
      event.preventDefault(); event.stopPropagation();
      const bounds = event.currentTarget.getBoundingClientRect();
      onMenu(task, { x: bounds.right - 24, y: bounds.top + 24 }, event.currentTarget);
    }}>
    <div className={`file-symbol ${task.status === "completed" ? "complete" : ""}`}><Icon name={task.status === "completed" ? "check" : "download"} size={23} /></div>
    <div className="task-body">
      <div className="task-heading"><h3 title={taskName(task)}>{taskName(task)}</h3><span className={`status-badge ${task.status}`}><span />{task.status === "queued" && queuePosition ? `等待第 ${queuePosition} 位` : statusLabels[task.status]}</span></div>
      <div className="task-source"><span className="protocol-tag">{task.spec.protocol.type === "http" ? "HTTP" : "BT"}</span><span title={source}>{host}</span><span className="task-created">{task.createdAtMs > 0 ? new Date(task.createdAtMs).toLocaleString("zh-CN", { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false }) : ""}</span></div>
      <div className={`progress-track ${!knownSize && active ? "indeterminate" : ""}`} role="progressbar" aria-label="下载进度" aria-valuemin={0} aria-valuemax={100} aria-valuenow={knownSize || task.status === "completed" ? Math.round(percentage) : undefined} aria-valuetext={task.status === "verifying" ? "正在校验文件" : knownSize ? `${percentage.toFixed(1)}%` : `已下载 ${formatBytes(progress.completedBytes)}`}><span style={{ width: `${percentage}%` }} /></div>
      <div className="task-metrics"><span>{formatBytes(progress.completedBytes)}{knownSize ? ` / ${formatBytes(progress.totalBytes!)}` : " · 总大小未知"}</span><span className="task-speed">{downloading ? `${formatBytes(progress.downloadBytesPerSec)}/s` : task.status === "completed" ? "下载完成" : statusLabels[task.status]}</span><span>{downloading ? `剩余 ${formatEta(progress.etaSeconds)}` : task.status === "completed" ? "100%" : knownSize ? `${percentage.toFixed(1)}%` : "—"}</span></div>
      {task.lastError && <div className="task-error"><p><span>{errorLabels[task.lastError.code] || "下载问题"}</span>{task.lastError.message}</p>
        <HttpAccessHelp task={task} disabled={busy} onEdit={() => onAction("options", task)} />
      </div>}
      {task.status === "paused" && <p className="interrupted-note">{canResumeTask(task) ? "进度已保留，继续前会核对本地文件及远端版本。" : task.resume?.reason || "没有可用的可靠断点，请重新下载。"}</p>}
      {task.status === "failed" && task.resume && <p className="interrupted-note">{task.resume.reason || `已保留 ${formatBytes(task.resume.durableBytes)} 可靠进度，可以继续下载。`}</p>}
    </div>
    <div className="task-actions">
      <button className="icon-button task-menu-trigger" type="button" title="更多操作" aria-label={`${taskName(task)} 的更多操作`} aria-haspopup="menu" aria-expanded={menuOpen} onClick={(event) => {
        const bounds = event.currentTarget.getBoundingClientRect();
        onMenu(task, { x: bounds.right, y: bounds.bottom + 4 }, event.currentTarget);
      }}>⋯</button>
      {canPauseTask(task) && <button className="icon-button" type="button" title="暂停下载" aria-label={`暂停下载 ${taskName(task)}`} disabled={busy} onClick={() => onAction("pause", task)}><Icon name="pause" size={18} /></button>}
      {canResumeTask(task) && <button className="icon-button" type="button" title="继续下载" aria-label={`继续下载 ${taskName(task)}`} disabled={busy} onClick={() => onAction("resume", task)}><Icon name="play" size={18} /></button>}
      {["queued", "preparing", "downloading", "verifying"].includes(task.status) && <button className="icon-button" type="button" title="取消下载" aria-label={`取消下载 ${taskName(task)}`} disabled={busy} onClick={() => onAction("cancel", task)}><Icon name="close" size={18} /></button>}
      {protocol.type === "http" && !canResumeTask(task) && ["completed", "failed", "cancelled", "paused"].includes(task.status) && <button className="icon-button" type="button" title="重新下载" aria-label={`重新下载 ${taskName(task)}`} disabled={busy} onClick={() => onAction("retry", task)}><Icon name="refresh" size={18} /></button>}
      <button className="icon-button" type="button" title="打开保存目录" aria-label={`打开 ${taskName(task)} 的保存目录`} disabled={busy} onClick={() => onAction("openDirectory", task)}><Icon name="folder" size={18} /></button>
      {!active && <button className="icon-button delete-action" type="button" title="删除任务" aria-label={`删除任务 ${taskName(task)}`} disabled={busy} onClick={() => onAction("delete", task)}><Icon name="trash" size={17} /></button>}
    </div>
  </article>;
}

function App() {
  const [view, setView] = useState<"home" | "queue" | "http" | "bt" | "tools">("home");
  const viewRef = useRef(view);
  viewRef.current = view;
  const [settingsOpen, setSettingsOpen] = useState(false);
  const { fontSize, changeFontSize, saveError } = useFontSize();
  const [input, setInput] = useState("");
  const [inputError, setInputError] = useState("");
  const [error, setError] = useState("");
  const [parsing, setParsing] = useState(false);
  const [draft, setDraft] = useState<ParsedDownloadInput | null>(null);
  const [defaults, setDefaults] = useState<DownloadDefaults | null>(null);
  const [tasks, setTasks] = useState<TaskSnapshot[]>([]);
  const [queue, setQueue] = useState<DownloadQueue>({ running: [], waiting: [], maxConcurrentDownloads: 3 });
  const [batchBusy, setBatchBusy] = useState(false);
  const batchBusyRef = useRef(false);
  const queueSequence = useRef(0);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(0);
  const [loading, setLoading] = useState(desktopAvailable);
  const [ready, setReady] = useState(!desktopAvailable);
  const [initAttempt, setInitAttempt] = useState(0);
  const [busyIds, setBusyIds] = useState<Set<string>>(new Set());
  const [contextMenu, setContextMenu] = useState<{ taskId: string; anchor: TaskMenuAnchor } | null>(null);
  const [infoTask, setInfoTask] = useState<TaskSnapshot | null>(null);
  const [optionsTask, setOptionsTask] = useState<TaskSnapshot | null>(null);
  const [deleteTask, setDeleteTask] = useState<TaskSnapshot | null>(null);
  const [deleteError, setDeleteError] = useState("");
  const [exportTask, setExportTask] = useState<TaskSnapshot | null>(null);
  const [exportError, setExportError] = useState("");
  const [actionNotice, setActionNotice] = useState<{ message: string; error: boolean } | null>(null);
  const busyIdsRef = useRef(new Set<string>());
  const menuTrigger = useRef<HTMLElement | null>(null);
  const dialogTrigger = useRef<HTMLElement | null>(null);
  const createTrigger = useRef<HTMLElement | null>(null);
  const newDownloadButton = useRef<HTMLButtonElement>(null);
  const pageRef = useRef(0);
  const sequence = useRef(0);
  const mounted = useRef(false);
  const readyRef = useRef(false);
  const parsingRef = useRef(false);
  const recentEvents = useRef(new Map<string, TaskSnapshot>());
  const refreshTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const linkInput = useRef<HTMLInputElement>(null);

  const closeMenu = useCallback((restoreFocus = true) => {
    setContextMenu(null);
    const focused = document.activeElement;
    if (restoreFocus && menuTrigger.current?.isConnected && (focused === document.body || focused?.closest(".task-context-menu"))) {
      menuTrigger.current.focus({ preventScroll: true });
    }
  }, []);

  function openMenu(task: TaskSnapshot, anchor: TaskMenuAnchor, trigger: HTMLElement) {
    menuTrigger.current = trigger;
    setContextMenu({ taskId: task.id, anchor });
  }

  function markBusy(id: string, busy: boolean) {
    if (busy) busyIdsRef.current.add(id); else busyIdsRef.current.delete(id);
    setBusyIds(new Set(busyIdsRef.current));
  }

  function rememberDialogTrigger() {
    const focused = document.activeElement;
    dialogTrigger.current = focused instanceof HTMLElement && focused !== document.body && !focused.closest(".task-context-menu")
      ? focused : menuTrigger.current;
  }

  function restoreDialogFocus() {
    const trigger = dialogTrigger.current;
    dialogTrigger.current = null;
    requestAnimationFrame(() => {
      if (trigger?.isConnected && !document.querySelector("dialog[open]")) trigger.focus({ preventScroll: true });
    });
  }

  function openNewTask(protocol: "http" | "bt", parsed?: ParsedDownloadInput) {
    createTrigger.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    closeMenu(false);
    setDraft(parsed ?? { protocol, url: "", suggestedName: "" });
  }

  function closeNewTask() {
    setDraft(null);
    const trigger = createTrigger.current;
    createTrigger.current = null;
    requestAnimationFrame(() => {
      if (document.querySelector("dialog[open]")) return;
      (trigger?.isConnected ? trigger : newDownloadButton.current ?? linkInput.current)?.focus({ preventScroll: true });
    });
  }

  const advanceDialogTasks = useCallback((incoming: readonly TaskSnapshot[]) => {
    const advance = (current: TaskSnapshot | null): TaskSnapshot | null => {
      if (!current) return current;
      let latest = current;
      for (const task of incoming) {
        if (task.id === current.id && task.revision > latest.revision) latest = task;
      }
      return latest;
    };
    // A viewed task can leave the page and the bounded event cache. Keep only
    // these open-dialog snapshots independently so their status never regresses.
    setInfoTask(advance);
    setOptionsTask(advance);
    setDeleteTask(advance);
    setExportTask(advance);
  }, []);

  const refreshQueue = useCallback(async () => {
    if (!desktopAvailable || !mounted.current) return;
    const request = ++queueSequence.current;
    try {
      const result = await downloadApi.queue();
      if (!mounted.current || request !== queueSequence.current) return;
      advanceDialogTasks([...result.running, ...result.waiting]);
      setQueue((current) => {
        const known = new Map([...current.running, ...current.waiting].map((task) => [task.id, task]));
        const advance = (task: TaskSnapshot) => {
          const event = recentEvents.current.get(task.id);
          const previous = known.get(task.id);
          let latest = previous && previous.revision > task.revision ? previous : task;
          if (event && event.revision > latest.revision) latest = event;
          return latest;
        };
        const entries = [...result.running, ...result.waiting].map(advance);
        return { ...result, running: entries.filter((task) => isActive(task.status) && task.status !== "queued"), waiting: entries.filter((task) => task.status === "queued") };
      });
    } catch (cause) { if (mounted.current && request === queueSequence.current) setError(errorMessage(cause)); }
  }, [advanceDialogTasks]);

  const refresh = useCallback(async (silent = false) => {
    if (!desktopAvailable || !mounted.current) return;
    const request = ++sequence.current;
    if (!silent) setLoading(true);
    try {
      const result = await downloadApi.list(pageRef.current * PAGE_SIZE, PAGE_SIZE);
      if (!mounted.current || request !== sequence.current) return;
      advanceDialogTasks(result.items);
      if (result.items.length === 0 && result.total > 0 && pageRef.current > 0) {
        const lastPage = Math.max(0, Math.ceil(result.total / PAGE_SIZE) - 1);
        pageRef.current = lastPage; setPage(lastPage); return;
      }
      setTasks((current) => result.items.map((item) => {
        const previous = current.find((entry) => entry.id === item.id);
        const event = recentEvents.current.get(item.id);
        let latest = previous && previous.revision > item.revision ? previous : item;
        if (event && event.revision > latest.revision) latest = event;
        return latest;
      }));
      setTotal(result.total);
    } catch (cause) { if (mounted.current && request === sequence.current) setError(errorMessage(cause)); }
    finally { if (mounted.current && request === sequence.current) setLoading(false); }
  }, [advanceDialogTasks]);

  const scheduleRefresh = useCallback(() => {
    if (refreshTimer.current) return;
    refreshTimer.current = setTimeout(() => { refreshTimer.current = null; void refresh(true); void refreshQueue(); }, 350);
  }, [refresh, refreshQueue]);

  const mergeEvent = useCallback((task: TaskSnapshot) => {
    const previous = recentEvents.current.get(task.id);
    if (previous && previous.revision > task.revision) return;
    advanceDialogTasks([task]);
    recentEvents.current.delete(task.id);
    recentEvents.current.set(task.id, task);
    while (recentEvents.current.size > 256) recentEvents.current.delete(recentEvents.current.keys().next().value!);
    setTasks((current) => current.map((item) => item.id === task.id && task.revision >= item.revision ? task : item));
    setQueue((current) => {
      const entries = [...current.running, ...current.waiting];
      const index = entries.findIndex((entry) => entry.id === task.id);
      if (index >= 0) {
        if (entries[index].revision > task.revision) return current;
        entries[index] = task;
      } else if (isActive(task.status)) entries.push(task);
      else return current;
      return { ...current, running: entries.filter((entry) => isActive(entry.status) && entry.status !== "queued"), waiting: entries.filter((entry) => entry.status === "queued") };
    });
    if (previous?.status !== task.status) scheduleRefresh();
  }, [scheduleRefresh, advanceDialogTasks]);

  useEffect(() => {
    mounted.current = true;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    if (!desktopAvailable) return () => { mounted.current = false; };
    setError(""); setLoading(true); setReady(false); readyRef.current = false;
    async function initialize() {
      try {
        const remove = await listen<TaskSnapshot>("task-updated", (event) => { if (!disposed) mergeEvent(event.payload); });
        if (disposed) { remove(); return; }
        unlisten = remove;
        readyRef.current = true; setReady(true);
        await Promise.all([
          refresh(),
          refreshQueue(),
          downloadApi.defaults().then((value) => { if (!disposed) setDefaults(value); }).catch((cause: unknown) => { if (!disposed) setError(`无法读取默认保存目录：${errorMessage(cause)}`); }),
        ]);
      } catch (cause) { if (!disposed) { setError(`无法连接下载服务：${errorMessage(cause)}`); setLoading(false); } }
    }
    void initialize();
    return () => {
      disposed = true; mounted.current = false; readyRef.current = false; sequence.current += 1; queueSequence.current += 1;
      unlisten?.();
      if (refreshTimer.current) { clearTimeout(refreshTimer.current); refreshTimer.current = null; }
    };
  }, [initAttempt, mergeEvent, refresh, refreshQueue]);

  useEffect(() => {
    if (view !== "queue" || !ready || !desktopAvailable) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      await refreshQueue();
      if (!disposed) timer = setTimeout(() => { void poll(); }, 1000);
    }
    void poll();
    return () => { disposed = true; clearTimeout(timer); };
  }, [view, ready, refreshQueue]);

  useEffect(() => { if (readyRef.current) void refresh(); }, [page, refresh]);
  useEffect(() => { closeMenu(false); }, [page, view, closeMenu]);
  useEffect(() => {
    if (contextMenu && ![...tasks, ...queue.running, ...queue.waiting].some((task) => task.id === contextMenu.taskId)) closeMenu(false);
  }, [tasks, queue, contextMenu, closeMenu]);

  async function prepareTask(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (parsingRef.current) return;
    setInputError("");
    if (!desktopAvailable) { setInputError("请使用 run.cmd 启动桌面应用后创建真实下载任务。"); return; }
    if (!input.trim()) { setInputError("请粘贴下载链接或 BT 磁力链。"); linkInput.current?.focus(); return; }
    if (!ready) { setInputError("下载服务尚未就绪，请先重试连接。"); return; }
    parsingRef.current = true; setParsing(true);
    try {
      const parsed = await downloadApi.parse(input.trim());
      if (!mounted.current || viewRef.current !== "home") return;
      setView(parsed.protocol); openNewTask(parsed.protocol, parsed);
    } catch (cause) { if (mounted.current && viewRef.current === "home") setInputError(errorMessage(cause)); }
    finally { parsingRef.current = false; setParsing(false); }
  }

  function taskCreated(task: TaskSnapshot) {
    mergeEvent(task);
    setDefaults((current) => ({ directory: task.spec.target.directory, maxRetries: current?.maxRetries ?? 2 }));
    closeNewTask(); setInput(""); setInputError(""); setView(task.spec.protocol.type);
    pageRef.current = 0; setPage(0);
    void refresh(true);
  }

  function latestTask(selected: TaskSnapshot) {
    const event = recentEvents.current.get(selected.id);
    let latest = selected;
    for (const listed of [...tasks, ...queue.running, ...queue.waiting]) {
      if (listed.id === selected.id && listed.revision > latest.revision) latest = listed;
    }
    if (event && event.revision > latest.revision) latest = event;
    return latest;
  }

  async function taskAction(action: TaskAction, selected: TaskSnapshot) {
    const task = latestTask(selected);
    if (action === "info") { rememberDialogTrigger(); setInfoTask(task); return; }
    if (action === "options") { rememberDialogTrigger(); setOptionsTask(task); return; }
    if (action === "exportIncomplete") {
      if (!batchBusyRef.current && !busyIdsRef.current.has(task.id) && canExportIncomplete(task)) {
        rememberDialogTrigger(); setExportError(""); setExportTask(task);
      }
      return;
    }
    if (action === "delete") {
      if (!batchBusyRef.current && !busyIdsRef.current.has(task.id) && !isActive(task.status)) { rememberDialogTrigger(); setDeleteError(""); setDeleteTask(task); }
      return;
    }
    const mutating = action === "cancel" || action === "retry" || action === "pause" || action === "resume" || action === "prioritize";
    if (mutating && (busyIdsRef.current.has(task.id) || batchBusyRef.current)) return;
    if (mutating) markBusy(task.id, true);
    setActionNotice(null);
    try {
      if (action === "copySource") {
        await downloadApi.copySource(task.id);
        setActionNotice({ message: task.spec.protocol.type === "http" ? "下载链接已复制" : "磁力链已复制", error: false });
      } else if (action === "openDirectory") await downloadApi.openDirectory(task.id);
      else if (action === "cancel" || action === "retry" || action === "pause" || action === "resume" || action === "prioritize") { mergeEvent(await downloadApi[action](task.id)); scheduleRefresh(); }
    } catch (cause) { setActionNotice({ message: `任务操作未完成：${errorMessage(cause)}`, error: true }); }
    finally { if (mutating) markBusy(task.id, false); }
  }

  async function batchAction(action: "pauseAll" | "resumeAll") {
    if (batchBusyRef.current || busyIdsRef.current.size > 0 || !ready) return;
    batchBusyRef.current = true; setBatchBusy(true); setActionNotice(null);
    try {
      const result = await downloadApi[action]();
      if (!mounted.current) return;
      const message = action === "pauseAll" ? `已请求暂停 ${result.changed} 项任务` : `已按创建顺序排队，新增 ${result.changed} 项任务`;
      const skipped = action === "pauseAll" ? "已结束或状态变化的任务" : "不可继续或超出队列容量的任务";
      const details = `${result.skipped ? `；跳过 ${result.skipped} 项${skipped}` : ""}${result.failed ? `；${result.failed} 项操作失败：${result.errors.slice(0, 3).join("；")}` : ""}`;
      setActionNotice({ message: message + details, error: result.failed > 0 });
      await Promise.all([refresh(true), refreshQueue()]);
    } catch (cause) { if (mounted.current) setActionNotice({ message: errorMessage(cause), error: true }); }
    finally { batchBusyRef.current = false; if (mounted.current) setBatchBusy(false); }
  }

  async function confirmExport() {
    if (!exportTask || busyIdsRef.current.has(exportTask.id) || batchBusyRef.current) return;
    const task = latestTask(exportTask);
    markBusy(task.id, true); setExportError("");
    try {
      const result = await downloadApi.exportIncomplete(task.id);
      if (!mounted.current || result === null) return;
      setExportTask(null); restoreDialogFocus();
      setActionNotice({ message: `已导出未完成文件（${formatBytes(result.exportedBytes)}）：${result.path}。原任务和断点保留。`, error: false });
    } catch (cause) { if (mounted.current) setExportError(errorMessage(cause)); }
    finally { markBusy(task.id, false); void refresh(true); void refreshQueue(); }
  }

  async function confirmDelete(deleteFiles: boolean) {
    if (!deleteTask || busyIdsRef.current.has(deleteTask.id)) return;
    const task = latestTask(deleteTask);
    if (isActive(task.status)) { setDeleteError("请先取消下载。"); return; }
    markBusy(task.id, true); setDeleteError("");
    try {
      await downloadApi.delete(task.id, deleteFiles);
      recentEvents.current.delete(task.id);
      setTasks((current) => current.filter((entry) => entry.id !== task.id));
      setDeleteTask(null);
      restoreDialogFocus();
      setActionNotice({ message: deleteFiles ? "任务及下载文件已删除" : "任务已删除", error: false });
      await refresh(true);
    } catch (cause) { setDeleteError(errorMessage(cause)); }
    finally { markBusy(task.id, false); }
  }

  const completedCount = tasks.filter((task) => task.status === "completed").length;
  const downloadSpeed = tasks.reduce((sum, task) => sum + (task.status === "downloading" ? task.progress.downloadBytesPerSec : 0), 0);
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE));
  const selectedMenuTask = contextMenu ? [...tasks, ...queue.running, ...queue.waiting].find((task) => task.id === contextMenu.taskId) : null;
  const menuTask = selectedMenuTask ? latestTask(selectedMenuTask) : null;
  const currentInfoTask = infoTask ? latestTask(infoTask) : null;
  const currentOptionsTask = optionsTask ? latestTask(optionsTask) : null;
  const currentDeleteTask = deleteTask ? latestTask(deleteTask) : null;
  const currentExportTask = exportTask ? latestTask(exportTask) : null;
  const inputForm = <form className="download-input-form hero-form" onSubmit={prepareTask}>
    <div className="url-input"><Icon name="link" size={21} /><input ref={linkInput} aria-label="下载链接或 BT 磁力链" value={input} onChange={(event) => { setInput(event.target.value); setInputError(""); }} placeholder="粘贴 HTTP / HTTPS 链接或 BT 磁力链" autoComplete="off" spellCheck={false} /></div><button className="button primary" type="submit" disabled={parsing || (desktopAvailable && !ready)}><Icon name="download" size={18} />{parsing ? "识别中…" : "下载"}</button>
  </form>;

  return <div className="app-shell">
    <aside className="sidebar">
      <div className="brand"><span className="brand-mark"><Icon name="download" size={24} /></span><div><strong>bitDLoader</strong><span>每一次下载，都有进展</span></div></div>
      <nav aria-label="主导航">
        <button type="button" className={`nav-item ${view === "home" ? "selected" : ""}`} onClick={() => setView("home")}><Icon name="home" /><span>主页</span></button>
        <button type="button" className={`nav-item ${view === "queue" ? "selected" : ""}`} aria-current={view === "queue" ? "page" : undefined} onClick={() => setView("queue")}><Icon name="activity" /><span>下载队列</span><span className="nav-count">{queue.running.length + queue.waiting.length}</span></button>
        <button type="button" className={`nav-item ${view === "http" ? "selected" : ""}`} onClick={() => setView("http")}><Icon name="download" /><span>HTTP 下载</span><span className="nav-count">{total}</span></button>
        <button type="button" className={`nav-item ${view === "bt" ? "selected" : ""}`} onClick={() => setView("bt")}><Icon name="link" /><span>BT 下载</span></button>
        <button type="button" className={`nav-item ${view === "tools" ? "selected" : ""}`} aria-current={view === "tools" ? "page" : undefined} onClick={() => setView("tools")}><Icon name="tools" /><span>工具</span></button>
      </nav>
      <div className="sidebar-bottom"><button className="nav-item settings-button" type="button" aria-haspopup="dialog" aria-expanded={settingsOpen} onClick={() => setSettingsOpen(true)}><Icon name="settings" /><span>设置</span></button><div className="local-note"><Icon name="shield" size={19} /><span>任务记录保存在本机<small>文件下载，安心掌握</small></span></div><div className="app-version"><span className={`service-dot ${ready && desktopAvailable ? "online" : ""}`} />{desktopAvailable ? ready ? "下载服务已就绪" : "正在连接服务" : "界面预览模式"}<span>v0.1.0</span></div></div>
    </aside>
    <main className="main-content">
      <div className={`page-content ${view === "home" ? "home-page" : view === "tools" ? "tools-content" : "downloads-page"}`}>
        {!desktopAvailable && <div className="notice preview-notice"><Icon name="info" size={18} /><span>当前为界面预览。请使用项目根目录的 <strong>run.cmd</strong> 启动桌面应用，进行真实下载。</span></div>}
        {error && <div className="notice error" role="alert"><Icon name="info" size={18} /><span>{error}</span><button type="button" onClick={() => setInitAttempt((value) => value + 1)}>重试连接</button><button className="notice-close" type="button" aria-label="关闭错误提示" onClick={() => setError("")}><Icon name="close" size={15} /></button></div>}
        {actionNotice && <div className={`notice task-action-notice ${actionNotice.error ? "is-error" : ""}`} role={actionNotice.error ? "alert" : "status"}><span>{actionNotice.message}</span><button type="button" aria-label="关闭任务操作提示" onClick={() => setActionNotice(null)}><Icon name="close" size={15} /></button></div>}
        {view === "home" ? <>
          <section className="hero"><div className="eyebrow"><span />YOUR DOWNLOAD WORKSPACE</div><div className="hero-graphic" aria-hidden="true"><span className="graphic-orbit one" /><span className="graphic-orbit two" /><span className="graphic-main"><Icon name="download" size={49} /></span><span className="graphic-small"><Icon name="check" size={18} /></span></div><h1>好好下载，<br /><span>从一个链接开始。</span></h1><p className="hero-description">粘贴下载地址，选择保存位置。<br />进度、速度和每一步的状态，都清楚可见。</p>{inputForm}{inputError && <p className="input-error" role="alert">{inputError}</p>}<div className="hero-footnote"><span><Icon name="shield" size={14} />支持可选文件完整性校验</span><span>识别 HTTP / HTTPS / 磁力链</span></div></section>
          <section className="overview-grid" aria-label="本页任务概览"><div><span className="stat-symbol blue"><Icon name="download" /></span><div><span>全部任务</span><strong>{total}<small>项</small></strong></div></div><div><span className="stat-symbol violet"><Icon name="activity" /></span><div><span>本页下载速度</span><strong>{formatBytes(downloadSpeed)}<small>/s</small></strong></div></div><div><span className="stat-symbol green"><Icon name="check" /></span><div><span>本页已完成</span><strong>{completedCount}<small>项</small></strong></div></div></section>
          <section className="getting-started"><div className="section-heading"><h2>让下载更简单</h2><span>你的文件，你的节奏</span></div><div className="feature-grid"><div><Icon name="folder" /><h3>保存在哪里，由你决定</h3><p>选择本地目录，同名文件自动改名，保留每一份文件。</p></div><div><Icon name="shield" /><h3>完成之后，再确认完整</h3><p>可填写 MD5 或 SHA-256，让文件完整性有据可查。</p></div><div><Icon name="activity" /><h3>下载过程，清晰可见</h3><p>实时查看下载进度；发生问题时，查看原因和详细信息。</p></div></div></section>
          {total > 0 && <button className="text-link view-all-link" type="button" onClick={() => setView("http")}>查看全部下载任务<Icon name="arrow" size={17} /></button>}
        </> : view === "tools" ? <ToolsPage /> : view === "queue" ? <DownloadQueueView queue={queue} ready={ready && desktopAvailable} busy={batchBusy || busyIds.size > 0}
          onResumeAll={() => { void batchAction("resumeAll"); }} onPauseAll={() => { void batchAction("pauseAll"); }}
          renderTask={(task, position) => <TaskCard key={task.id} task={task} queuePosition={position} busy={batchBusy || busyIds.has(task.id)} menuOpen={contextMenu?.taskId === task.id} onMenu={openMenu} onAction={taskAction} />} /> : <>
          <div className="page-title"><div><div className="eyebrow">DOWNLOADS</div><h1>{view === "http" ? "HTTP 下载" : "BT 下载"}{view === "http" && <span>{total}</span>}</h1><p>文件、进度与状态，在这里一目了然。</p></div><div className="page-actions">{view === "http" && <button className="button secondary" type="button" onClick={() => { setError(""); void refresh(); }} disabled={loading || !desktopAvailable || !ready}><Icon name="refresh" size={17} />刷新</button>}<button ref={newDownloadButton} className="button primary" type="button" aria-haspopup="dialog" aria-expanded={draft !== null} onClick={() => openNewTask(view === "bt" ? "bt" : "http")}><Icon name="download" size={18} />下载</button></div></div>
          <section className="task-list-section" aria-label={view === "http" ? "HTTP 下载任务" : "BT 下载任务"}><div className="list-heading"><span>任务列表</span><span>{view === "bt" ? "BT 磁力链" : total > 0 ? `第 ${page + 1} / ${totalPages} 页 · 每页 ${PAGE_SIZE} 项` : "支持 HTTP 与 HTTPS"}</span></div>
            {view === "bt" ? <div className="empty-state"><div className="empty-illustration"><Icon name="link" size={40} /></div><h2>BT 下载暂未开放</h2><p>点击“下载”可填写磁力链并查看选项。</p></div> : loading && tasks.length === 0 ? <div className="empty-state"><span className="loading-spinner" /><h2>正在读取下载任务</h2><p>稍等片刻，任务记录即将显示。</p></div> : tasks.length === 0 ? <div className="empty-state"><div className="empty-illustration"><Icon name="download" size={40} /><span><Icon name="plus" size={16} /></span></div><h2>从第一份文件开始</h2><p>点击“下载”，填写链接并设置下载选项。</p><button className="button secondary" type="button" onClick={() => openNewTask("http")}><Icon name="plus" size={17} />新建下载</button></div> : <div className={`task-list ${loading ? "refreshing" : ""}`}>{tasks.map((task) => <TaskCard key={task.id} task={task} busy={batchBusy || busyIds.has(task.id)} menuOpen={contextMenu?.taskId === task.id} onMenu={openMenu} onAction={taskAction} />)}</div>}
            {view === "http" && total > PAGE_SIZE && <div className="pagination"><span>共 {total} 项任务</span><div><button className="button secondary" type="button" disabled={page === 0 || loading} onClick={() => { pageRef.current = page - 1; setPage(page - 1); }}>上一页</button><span>{page + 1} / {totalPages}</span><button className="button secondary" type="button" disabled={page + 1 >= totalPages || loading} onClick={() => { pageRef.current = page + 1; setPage(page + 1); }}>下一页</button></div></div>}
          </section>{view === "http" && <p className="list-footnote"><Icon name="info" size={14} />删除时可选择同时删除下载文件。</p>}
        </>}
      </div>
    </main>
    {draft && <HttpTaskDialog key={draft.protocol} draft={draft} defaults={defaults} onClose={closeNewTask} onCreated={taskCreated} />}
    {settingsOpen && <SettingsDialog fontSize={fontSize} onFontSizeChange={changeFontSize} saveError={saveError} onClose={() => setSettingsOpen(false)} onQueueSaved={() => { void refreshQueue(); }} />}
    {contextMenu && menuTask && <TaskContextMenu key={menuTask.id} task={menuTask} busy={batchBusy || busyIds.has(menuTask.id)} anchor={contextMenu.anchor} onAction={taskAction} onClose={closeMenu} />}
    {currentInfoTask && <TaskInfoDialog key={currentInfoTask.id} task={currentInfoTask} editDisabled={batchBusy || busyIds.has(currentInfoTask.id)}
      onEditSource={() => { setInfoTask(null); setOptionsTask(latestTask(currentInfoTask)); }}
      onClose={() => { setInfoTask(null); restoreDialogFocus(); }} />}
    {currentOptionsTask && <TaskOptionsDialog key={currentOptionsTask.id} task={currentOptionsTask} readOnly={batchBusy || busyIds.has(currentOptionsTask.id)} onClose={() => { setOptionsTask(null); restoreDialogFocus(); }} onSaved={(updated) => { mergeEvent(updated); setOptionsTask(null); restoreDialogFocus(); void refresh(true); }} />}
    {currentDeleteTask && <DeleteTaskDialog key={currentDeleteTask.id} task={currentDeleteTask} busy={busyIds.has(currentDeleteTask.id)} error={deleteError} onClose={() => { if (!busyIdsRef.current.has(currentDeleteTask.id)) { setDeleteTask(null); restoreDialogFocus(); } }} onConfirm={(deleteFiles) => { void confirmDelete(deleteFiles); }} />}
    {currentExportTask && <ExportIncompleteDialog key={currentExportTask.id} task={currentExportTask} busy={busyIds.has(currentExportTask.id)} error={exportError}
      onClose={() => { if (!busyIdsRef.current.has(currentExportTask.id)) { setExportTask(null); restoreDialogFocus(); } }} onConfirm={() => { void confirmExport(); }} />}
  </div>;
}

export default App;
