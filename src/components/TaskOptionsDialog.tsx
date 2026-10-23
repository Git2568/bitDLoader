import { useEffect, useId, useRef, useState } from "react";
import type { FormEvent } from "react";
import { desktopAvailable, downloadApi, errorMessage } from "../lib/download-api";
import { formatBytes, isActive, taskName } from "../types/task";
import type { HttpHeader, RateLimit, TaskSnapshot, TaskSpec } from "../types/task";
import DownloadOptionsLayout from "./DownloadOptionsLayout";
import type { OptionsTab } from "./DownloadOptionsLayout";
import Icon from "./Icon";
import "./TaskOptionsDialog.css";

type LimitMode = RateLimit["type"];
type ChecksumMode = "none" | "md5" | "sha256";

function initialLimit(limit: RateLimit): { value: string; unit: string } {
  if (limit.type !== "bytes_per_second") return { value: "", unit: "1048576" };
  const unit = limit.value % 1048576 === 0 ? 1048576 : limit.value % 1024 === 0 ? 1024 : 1;
  return { value: String(limit.value / unit), unit: String(unit) };
}

function describeLimit(limit: RateLimit): string {
  if (limit.type === "inherit") return "继承默认设置";
  if (limit.type === "unlimited") return "不限速";
  return `${formatBytes(limit.value)}/s`;
}

export default function TaskOptionsDialog({ task, readOnly = false, onClose, onSaved }: {
  task: TaskSnapshot;
  readOnly?: boolean;
  onClose: () => void;
  onSaved: (task: TaskSnapshot) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const submitting = useRef(false);
  const headingId = useId();
  const fieldId = useId();
  // Keep the opening revision and specification stable while progress events arrive.
  const [original] = useState(task);
  const [openedReadOnly] = useState(readOnly || !["failed", "cancelled", "paused"].includes(task.status));
  const baseline = original.spec;
  const http = baseline.protocol.type === "http" ? baseline.protocol : null;
  const initialRate = initialLimit(baseline.options.downloadLimit);
  const [url, setUrl] = useState(http?.url ?? "");
  const [directory, setDirectory] = useState(baseline.target.directory);
  const [name, setName] = useState(baseline.target.name ?? "");
  const [conflict, setConflict] = useState(baseline.options.fileConflict);
  const [limitMode, setLimitMode] = useState<LimitMode>(baseline.options.downloadLimit.type);
  const [limit, setLimit] = useState(initialRate.value);
  const [unit, setUnit] = useState(initialRate.unit);
  const [proxy, setProxy] = useState(baseline.options.proxy.type);
  const [retries, setRetries] = useState(http?.options.maxRetries?.toString() ?? "");
  const [headers, setHeaders] = useState(http?.options.headers.map((header) => `${header.name}: ${header.value}`).join("\n") ?? "");
  const [algorithm, setAlgorithm] = useState<ChecksumMode>(baseline.checksum?.algorithm ?? "none");
  const [hash, setHash] = useState(baseline.checksum?.expected ?? "");
  const [tab, setTab] = useState<OptionsTab>("basic");
  const [error, setError] = useState("");
  const [errorField, setErrorField] = useState("");
  const [busy, setBusy] = useState(false);
  const [choosing, setChoosing] = useState(false);
  const stale = task.revision !== original.revision;
  const canEdit = !readOnly && !openedReadOnly && !stale && desktopAvailable && http !== null && task.id === original.id
    && ["failed", "cancelled", "paused"].includes(task.status);
  const locked = !canEdit || busy || choosing;

  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);

  useEffect(() => {
    if (error && errorField && !busy && !choosing) document.getElementById(errorField)?.focus();
  }, [error, errorField, busy, choosing]);

  let explanation = "保存仅修改下次下载的选项，不会自动启动；已有过程与诊断记录仍属于修改前的一轮下载。";
  if (readOnly) explanation = "任务操作正在处理中，暂时只能查看。";
  else if (!http) explanation = "BT 下载引擎尚未接入，当前仅查看已有任务选项。";
  else if (task.status === "completed") explanation = "已完成任务的选项仅供查看，以保留实际下载文件的位置。";
  else if (isActive(task.status)) explanation = "下载运行中，选项仅供查看。请先取消任务，再重新打开选项修改。";
  else if (stale || openedReadOnly) explanation = "任务状态或选项已变化，请关闭后重新打开，以查看或修改最新选项。";
  else if (!desktopAvailable) explanation = "浏览器预览仅供查看，请在桌面程序中修改任务选项。";
  else if (!canEdit) explanation = "当前任务状态下选项仅供查看。";

  function validationError(message: string, targetTab?: OptionsTab, field?: string) {
    if (targetTab) setTab(targetTab);
    setError(message);
    setErrorField(field ? `${fieldId}-${field}` : "");
  }

  async function chooseDirectory() {
    if (locked) return;
    setChoosing(true);
    setError("");
    setErrorField("");
    try {
      const selected = await downloadApi.chooseDirectory();
      if (selected) setDirectory(selected);
    } catch (cause) {
      validationError(errorMessage(cause), undefined, "directory");
    } finally {
      setChoosing(false);
    }
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!canEdit || !http || submitting.current || choosing) return;
    setError("");
    setErrorField("");

    let cleanUrl: string;
    try {
      const parsed = new URL(url.trim());
      if (!["http:", "https:"].includes(parsed.protocol) || !parsed.hostname) throw new Error();
      if (parsed.username || parsed.password) {
        validationError("下载地址不能包含账号密码，请改用 Authorization 请求头。", undefined, "url");
        return;
      }
      cleanUrl = parsed.href;
    } catch {
      validationError("请输入有效的 HTTP 或 HTTPS 下载地址。", undefined, "url");
      return;
    }
    if (!directory.trim()) { validationError("请选择或填写保存目录。", undefined, "directory"); return; }
    const cleanName = name.trim();
    if (cleanName && (/[<>:\"/\\|?*\x00-\x1f\x7f-\x9f]/.test(cleanName) || /[. ]$/.test(name)
      || /^(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)/i.test(cleanName) || Array.from(cleanName).length > 240)) {
      validationError("请使用合法的文件名，避免特殊字符、系统保留名称和末尾的点或空格，最多 240 字。", "basic", "name"); return;
    }

    let downloadLimit: RateLimit = { type: "inherit" };
    if (limitMode === "unlimited") downloadLimit = { type: "unlimited" };
    if (limitMode === "bytes_per_second") {
      const bytesPerSecond = Number(limit) * Number(unit);
      if (!limit.trim() || !Number.isFinite(bytesPerSecond) || bytesPerSecond < 1
        || !Number.isSafeInteger(Math.floor(bytesPerSecond))) {
        validationError("限速值必须大于 0，且至少为 1 B/s。", "download", "limit"); return;
      }
      downloadLimit = { type: "bytes_per_second", value: Math.floor(bytesPerSecond) };
    }
    if (proxy === "profile") { validationError("当前版本不支持自定义代理配置，请选择系统代理或直接连接。", "download", "proxy"); return; }
    const retryCount = retries.trim() ? Number(retries) : null;
    if (retryCount !== null && (!Number.isInteger(retryCount) || retryCount < 0 || retryCount > 10)) {
      validationError("重试次数应为 0 到 10 之间的整数，留空继承默认设置。", "advanced", "retries"); return;
    }

    const requestHeaders: HttpHeader[] = [];
    const encoder = new TextEncoder();
    let headerBytes = 0;
    for (const [index, line] of headers.split(/\r?\n/).entries()) {
      if (!line.trim()) continue;
      const colon = line.indexOf(":");
      const headerName = line.slice(0, colon).trim();
      const headerValue = line.slice(colon + 1).trim();
      if (colon < 1 || !/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(headerName) || /[\x00-\x08\x0a-\x1f\x7f]/.test(headerValue)) {
        validationError(`第 ${index + 1} 行请求头格式有误，请使用 Name: Value。`, "advanced", "headers"); return;
      }
      if (["range", "host", "content-length", "transfer-encoding", "accept-encoding"].includes(headerName.toLowerCase())) {
        validationError(`请求头 ${headerName} 由下载引擎管理，请移除该项。`, "advanced", "headers"); return;
      }
      headerBytes += encoder.encode(headerName).length + encoder.encode(headerValue).length;
      requestHeaders.push({ name: headerName, value: headerValue });
      if (requestHeaders.length > 64 || headerBytes > 32768) {
        validationError("请求头最多 64 项，总大小不能超过 32 KiB。", "advanced", "headers"); return;
      }
    }
    const cleanHash = hash.trim().toLowerCase();
    if (algorithm !== "none" && cleanHash && !new RegExp(`^[a-f0-9]{${algorithm === "md5" ? 32 : 64}}$`).test(cleanHash)) {
      validationError(`${algorithm === "md5" ? "MD5" : "SHA-256"} 校验值应为 ${algorithm === "md5" ? 32 : 64} 位十六进制字符。`, "basic", "hash"); return;
    }

    const spec: TaskSpec = {
      ...baseline,
      target: { directory: directory.trim(), name: cleanName || null },
      options: { ...baseline.options, downloadLimit, proxy: { type: proxy }, fileConflict: conflict },
      protocol: { ...http, url: cleanUrl, options: { ...http.options, headers: requestHeaders, maxRetries: retryCount } },
      checksum: algorithm !== "none" && cleanHash ? { algorithm, expected: cleanHash } : null,
    };
    submitting.current = true;
    setBusy(true);
    try {
      onSaved(await downloadApi.updateOptions(original.id, spec, original.revision));
    } catch (cause) {
      const message = errorMessage(cause);
      if (/请求头/.test(message)) validationError(message, "advanced", "headers");
      else if (/重试|maxRetries/.test(message)) validationError(message, "advanced", "retries");
      else if (/校验/.test(message)) validationError(message, "basic", algorithm === "none" ? "checksum" : "hash");
      else if (/输出名称|文件名/.test(message)) validationError(message, "basic", "name");
      else if (/代理|Proxy/.test(message)) validationError(message, "download", "proxy");
      else if (/限速/.test(message)) validationError(message, "download", "limit-mode");
      else if (/目录/.test(message)) validationError(message, undefined, "directory");
      else if (/URL|链接|主机名/.test(message)) validationError(message, undefined, "url");
      else setError(message);
      submitting.current = false;
      setBusy(false);
    }
  }

  const bt = baseline.protocol.type === "bt" ? baseline.protocol : null;
  const sourceLabel = http ? "下载链接" : bt?.source.type === "magnet" ? "磁力链" : "种子文件";
  const sourceValue = http ? url : !bt ? "" : bt.source.type === "magnet" ? bt.source.uri : bt.source.path;

  return <dialog ref={dialog} className="task-dialog task-options-dialog download-options-dialog" aria-labelledby={headingId}
    onCancel={(event) => { event.preventDefault(); if (!busy && !choosing) onClose(); }}>
    <form onSubmit={save} noValidate>
      <header className="dialog-header">
        <Icon name="settings" size={21} />
        <div className="task-options-heading"><h2 id={headingId}>任务选项</h2><p title={taskName(original)}>{taskName(original)}</p></div>
        <button type="button" className="icon-button dialog-close" aria-label="关闭任务选项" disabled={busy || choosing} onClick={onClose}><Icon name="close" /></button>
      </header>
      <DownloadOptionsLayout tab={tab} onTabChange={setTab}
        sourceLabel={sourceLabel} sourceId={`${fieldId}-url`}
        sourceControl={<input id={`${fieldId}-url`} type={http ? "url" : "text"} value={sourceValue} readOnly={locked}
          onChange={(event) => setUrl(event.target.value)} spellCheck={false} autoComplete="off" />}
        directoryId={`${fieldId}-directory`}
        directoryControl={<div className="download-options-directory"><input id={`${fieldId}-directory`} value={directory} readOnly={locked} onChange={(event) => setDirectory(event.target.value)} />{canEdit && <button type="button" className="button secondary" disabled={locked} onClick={chooseDirectory}><Icon name="folder" size={16} />{choosing ? "选择中…" : "选择"}</button>}</div>}>
        <p className="task-options-explanation">{explanation}</p>
        {error && <div className="notice error" role="alert"><Icon name="info" size={18} /><span>{error}</span></div>}
        {tab === "basic" && <>
          <div className="download-options-row"><label htmlFor={`${fieldId}-name`}>文件名</label><input id={`${fieldId}-name`} value={name} readOnly={locked} onChange={(event) => setName(event.target.value)} placeholder="留空，自动命名" /></div>
          <div className="download-options-row"><label htmlFor={`${fieldId}-conflict`}>同名文件</label><select id={`${fieldId}-conflict`} value={conflict} disabled={locked} onChange={(event) => setConflict(event.target.value as typeof conflict)}><option value="rename">自动重命名，保留已有文件</option><option value="fail">停止下载并提示</option></select></div>
          <div className="download-options-row"><label htmlFor={`${fieldId}-checksum`}>完整性校验</label><select id={`${fieldId}-checksum`} value={algorithm} disabled={locked} onChange={(event) => setAlgorithm(event.target.value as ChecksumMode)}><option value="none">不校验</option><option value="md5">MD5</option><option value="sha256">SHA-256</option></select></div>
          {algorithm !== "none" && <div className="download-options-row"><label htmlFor={`${fieldId}-hash`}>预期校验值</label><input id={`${fieldId}-hash`} className="mono" value={hash} readOnly={locked} onChange={(event) => setHash(event.target.value)} placeholder={`${algorithm === "md5" ? 32 : 64} 位十六进制字符，留空不校验`} spellCheck={false} autoComplete="off" /></div>}
        </>}
        {tab === "download" && <>
          <div className="download-options-row"><label htmlFor={`${fieldId}-limit-mode`}>下载限速</label><div className="download-options-limit"><select id={`${fieldId}-limit-mode`} value={limitMode} disabled={locked} onChange={(event) => setLimitMode(event.target.value as LimitMode)}><option value="inherit">继承默认设置</option><option value="unlimited">不限速</option><option value="bytes_per_second">自定义上限</option></select>{limitMode === "bytes_per_second" && <><input id={`${fieldId}-limit`} aria-label="下载速度上限" type="number" min="0.001" step="any" inputMode="decimal" value={limit} readOnly={locked} onChange={(event) => setLimit(event.target.value)} /><select aria-label="限速单位" value={unit} disabled={locked} onChange={(event) => setUnit(event.target.value)}><option value="1048576">MiB/s</option><option value="1024">KiB/s</option><option value="1">B/s</option></select></>}</div></div>
          <div className="download-options-row"><label htmlFor={`${fieldId}-proxy`}>网络代理</label><select id={`${fieldId}-proxy`} value={proxy} disabled={locked} onChange={(event) => setProxy(event.target.value as typeof proxy)}><option value="inherit">使用全局代理设置</option><option value="direct">直接连接</option>{proxy === "profile" && <option value="profile">自定义配置（当前版本不支持）</option>}</select></div>
          {bt && <div className="download-options-row"><label htmlFor={`${fieldId}-upload`}>上传限速</label><input id={`${fieldId}-upload`} value={describeLimit(bt.options.uploadLimit)} readOnly /></div>}
        </>}
        {tab === "advanced" && http && <>
          <div className="download-options-row"><label htmlFor={`${fieldId}-retries`}>最大重试次数</label><input id={`${fieldId}-retries`} type="number" min="0" max="10" step="1" value={retries} readOnly={locked} onChange={(event) => setRetries(event.target.value)} placeholder="继承默认设置；0 表示不重试" /></div>
          <div className="download-options-row task-options-headers"><label htmlFor={`${fieldId}-headers`}>自定义请求头</label><div className="download-options-control"><textarea id={`${fieldId}-headers`} className="mono" rows={3} value={headers} readOnly={locked} onChange={(event) => setHeaders(event.target.value)} spellCheck={false} autoComplete="off" placeholder="Referer: https://example.com" /><p className="download-options-note">可选，每行 Name: Value。</p></div></div>
        </>}
        {tab === "advanced" && bt && <>
          <div className="download-options-row"><label htmlFor={`${fieldId}-sequence`}>下载顺序</label><input id={`${fieldId}-sequence`} value={bt.options.sequential ? "顺序下载" : "默认顺序"} readOnly /></div>
          <div className="download-options-row"><label htmlFor={`${fieldId}-seed`}>做种策略</label><input id={`${fieldId}-seed`} value={{ inherit: "继承默认设置", stop_after_download: "下载完成后停止", until_stopped: "持续至手动停止" }[bt.options.seedPolicy]} readOnly /></div>
          <div className="download-options-row"><label htmlFor={`${fieldId}-files`}>选择的文件</label><input id={`${fieldId}-files`} value={bt.options.selectedFiles === null ? "所有文件" : bt.options.selectedFiles.length ? bt.options.selectedFiles.join("、") : "未选择文件"} readOnly /></div>
        </>}
      </DownloadOptionsLayout>
      <footer className="dialog-footer"><div><button type="button" className="button secondary" disabled={busy || choosing} onClick={onClose}>{canEdit ? "取消" : "关闭"}</button>{canEdit && <button type="submit" className="button primary" disabled={busy || choosing}><Icon name="check" size={17} />{busy ? "正在保存…" : "保存选项"}</button>}</div></footer>
    </form>
  </dialog>;
}
