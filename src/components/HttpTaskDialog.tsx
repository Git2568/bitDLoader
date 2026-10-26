import { useEffect, useId, useRef, useState } from "react";
import type { FormEvent } from "react";
import { desktopAvailable, downloadApi, errorMessage } from "../lib/download-api";
import { HttpHeadersError, parseHttpHeaders } from "../lib/http-headers";
import { taskProxyChoice } from "../lib/proxy-settings";
import type { DownloadDefaults, HttpHeader, ParsedDownloadInput, ProxyChoice, RateLimit, TaskSnapshot, TaskSpec } from "../types/task";
import DownloadOptionsLayout from "./DownloadOptionsLayout";
import type { OptionsTab } from "./DownloadOptionsLayout";
import Icon from "./Icon";
import HttpRefererField from "./HttpRefererField";
import TaskProxyFields from "./TaskProxyFields";

export default function HttpTaskDialog({ draft, defaults, onClose, onCreated }: {
  draft: ParsedDownloadInput;
  defaults: DownloadDefaults | null;
  onClose: () => void;
  onCreated: (task: TaskSnapshot) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const submitting = useRef(false);
  const directoryEdited = useRef(false);
  const retriesEdited = useRef(false);
  const headingId = useId();
  const fieldId = useId();
  const [tab, setTab] = useState<OptionsTab>("basic");
  const [url, setUrl] = useState(draft.url);
  const [directory, setDirectory] = useState(defaults?.directory ?? "");
  const [name, setName] = useState("");
  const [conflict, setConflict] = useState<"rename" | "fail">("rename");
  const [limitMode, setLimitMode] = useState<RateLimit["type"]>("inherit");
  const [limit, setLimit] = useState("");
  const [unit, setUnit] = useState("1048576");
  const [connections, setConnections] = useState("auto");
  const [proxy, setProxy] = useState<ProxyChoice["type"]>("inherit");
  const [proxyAddress, setProxyAddress] = useState("");
  const [headers, setHeaders] = useState("");
  const [referer, setReferer] = useState("");
  const [retries, setRetries] = useState(String(defaults?.maxRetries ?? 2));
  const [algorithm, setAlgorithm] = useState<"none" | "md5" | "sha256">("none");
  const [hash, setHash] = useState("");
  const [error, setError] = useState("");
  const [errorField, setErrorField] = useState("");
  const [busy, setBusy] = useState(false);
  const [choosing, setChoosing] = useState(false);
  const isHttp = draft.protocol === "http";
  const locked = busy || choosing;

  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);

  useEffect(() => {
    if (!directoryEdited.current && defaults?.directory) setDirectory(defaults.directory);
    if (!retriesEdited.current && defaults) setRetries(String(defaults.maxRetries));
  }, [defaults]);

  useEffect(() => {
    if (error && errorField && !busy && !choosing) document.getElementById(errorField)?.focus();
  }, [error, errorField, busy, choosing]);

  function invalid(message: string, field: string, page?: OptionsTab) {
    if (page) setTab(page);
    setError(message);
    setErrorField(`${fieldId}-${field}`);
  }

  async function chooseDirectory() {
    if (!desktopAvailable || locked || submitting.current) return;
    setChoosing(true);
    setError("");
    try {
      const selected = await downloadApi.chooseDirectory();
      if (selected) {
        directoryEdited.current = true;
        setDirectory(selected);
      }
    } catch (cause) {
      invalid(errorMessage(cause), "directory");
    } finally {
      setChoosing(false);
    }
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (submitting.current || choosing || !isHttp || !desktopAvailable) return;
    setError("");
    setErrorField("");
    let cleanUrl: string;
    try {
      const parsed = new URL(url.trim());
      if (!["http:", "https:"].includes(parsed.protocol) || !parsed.hostname) throw new Error();
      if (parsed.username || parsed.password) {
        invalid("下载链接不能包含账号密码，请改用 Authorization 请求头。", "url");
        return;
      }
      parsed.hash = "";
      cleanUrl = parsed.href;
    } catch {
      invalid("请输入有效的 HTTP 或 HTTPS 下载链接。", "url"); return;
    }
    if (!directory.trim()) { invalid("请选择或填写保存目录。", "directory"); return; }
    const cleanName = name.trim();
    if (cleanName && (/[<>:"/\\|?*\x00-\x1f\x7f-\x9f]/.test(cleanName) || /[. ]$/.test(name)
      || /^(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)/i.test(cleanName) || Array.from(cleanName).length > 240)) {
      invalid("请使用合法的文件名，避免特殊字符、系统保留名称和末尾的点或空格，最多 240 字。", "name", "basic"); return;
    }
    let downloadLimit: RateLimit = { type: "inherit" };
    if (limitMode === "unlimited") downloadLimit = { type: "unlimited" };
    if (limitMode === "bytes_per_second") {
      const bytesPerSec = Number(limit) * Number(unit);
      if (!limit.trim() || !Number.isFinite(bytesPerSec) || bytesPerSec < 1 || !Number.isSafeInteger(Math.floor(bytesPerSec))) {
        invalid("限速值必须大于 0，且至少为 1 B/s。", "limit", "download"); return;
      }
      downloadLimit = { type: "bytes_per_second", value: Math.floor(bytesPerSec) };
    }
    const maxConnections = connections === "auto" ? null : Number(connections);
    if (maxConnections !== null && ![1, 2, 4].includes(maxConnections)) {
      invalid("下载连接请选择自动、单连接、2 连接或 4 连接。", "connections", "download"); return;
    }
    let taskProxy: ProxyChoice;
    try { taskProxy = taskProxyChoice(proxy, proxyAddress); }
    catch (cause) { invalid(errorMessage(cause), proxy === "custom" ? "proxy-address" : "proxy", "download"); return; }
    const retryCount = retries.trim() ? Number(retries) : null;
    if (retryCount !== null && (!Number.isInteger(retryCount) || retryCount < 0 || retryCount > 10)) {
      invalid("重试次数应为 0 到 10 之间的整数，留空继承默认设置。", "retries", "advanced"); return;
    }
    let requestHeaders: HttpHeader[];
    try { requestHeaders = parseHttpHeaders(headers, referer); }
    catch (cause) {
      invalid(errorMessage(cause), cause instanceof HttpHeadersError ? cause.field : "headers", "advanced"); return;
    }
    const cleanHash = hash.trim().toLowerCase();
    if (algorithm !== "none" && cleanHash && !new RegExp(`^[a-f0-9]{${algorithm === "md5" ? 32 : 64}}$`).test(cleanHash)) {
      invalid(`${algorithm === "md5" ? "MD5" : "SHA-256"} 校验值应为 ${algorithm === "md5" ? 32 : 64} 位十六进制字符。`, "hash", "basic"); return;
    }
    submitting.current = true;
    setBusy(true);
    let creating = false;
    try {
      const parsed = await downloadApi.parse(cleanUrl);
      if (parsed.protocol !== "http") {
        invalid("此窗口仅接受 HTTP 或 HTTPS 下载链接。", "url");
        return;
      }
      const spec: TaskSpec = {
        target: { directory: directory.trim(), name: cleanName || null },
        options: {
          priority: "normal", startPaused: false, downloadLimit,
          proxy: taskProxy, fileConflict: conflict,
        },
        protocol: { type: "http", url: parsed.url, options: { maxConnections, headers: requestHeaders, maxRetries: retryCount } },
        checksum: algorithm !== "none" && cleanHash ? { algorithm, expected: cleanHash } : null,
      };
      creating = true;
      onCreated(await downloadApi.create(spec));
    } catch (cause) {
      const message = errorMessage(cause);
      if (!creating) invalid(message, "url");
      else if (/目录/.test(message)) invalid(message, "directory");
      else if (/输出名称|文件名/.test(message)) invalid(message, "name", "basic");
      else if (/校验/.test(message)) invalid(message, "hash", "basic");
      else if (/来源网页|Referer/.test(message)) invalid(message, "referer", "advanced");
      else if (/请求头/.test(message)) invalid(message, "headers", "advanced");
      else if (/重试|maxRetries/.test(message)) invalid(message, "retries", "advanced");
      else if (/下载连接|连接数|maxConnections/.test(message)) invalid(message, "connections", "download");
      else if (/代理|Proxy/.test(message)) invalid(message, proxy === "custom" ? "proxy-address" : "proxy", "download");
      else setError(message);
    } finally {
      submitting.current = false;
      setBusy(false);
    }
  }

  return <dialog ref={dialog} className="task-dialog download-options-dialog" aria-labelledby={headingId}
    onCancel={(event) => { event.preventDefault(); if (!locked) onClose(); }}>
    <form onSubmit={submit} noValidate>
      <header className="dialog-header">
        <Icon name="download" size={22} />
        <div><h2 id={headingId}>新建 {isHttp ? "HTTP" : "BT"} 下载</h2></div>
        <button type="button" className="icon-button dialog-close" aria-label="关闭新建任务" title="关闭" onClick={onClose} disabled={locked}><Icon name="close" /></button>
      </header>
      <DownloadOptionsLayout tab={tab} onTabChange={setTab} sourceLabel={isHttp ? "下载链接" : "磁力链"}
        sourceId={`${fieldId}-url`}
        sourceControl={<input id={`${fieldId}-url`} autoFocus value={url} disabled={locked} onChange={(event) => setUrl(event.target.value)} placeholder={isHttp ? "https://example.com/file.zip" : "magnet:?xt=urn:btih:…"} autoComplete="off" spellCheck={false} />}
        directoryId={`${fieldId}-directory`}
        directoryControl={<div className="download-options-directory">
          <input id={`${fieldId}-directory`} value={directory} disabled={locked} onChange={(event) => { directoryEdited.current = true; setDirectory(event.target.value); }} placeholder="请选择或填写保存目录" />
          <button type="button" className="button secondary" onClick={chooseDirectory} disabled={locked || !desktopAvailable} title="选择目录"><Icon name="folder" size={16} />{choosing ? "选择中…" : "选择"}</button>
        </div>}>
        {error && <div className="notice error" role="alert"><Icon name="info" size={18} /><span>{error}</span></div>}
        {!isHttp && <p className="download-options-note">BT 下载暂未开放，当前可预览选项。</p>}
        {isHttp && !desktopAvailable && <p className="download-options-note">浏览器仅供预览，请在桌面程序中创建下载任务。</p>}
        <fieldset disabled={locked} className="dialog-fieldset">
          {tab === "basic" && <>
            <div className="download-options-row"><label htmlFor={`${fieldId}-name`}>文件名</label><input id={`${fieldId}-name`} value={name} onChange={(event) => setName(event.target.value)} placeholder={draft.suggestedName || (isHttp ? "留空，由服务器提供文件名" : "留空，由磁力链元数据提供")} /></div>
            <div className="download-options-row"><label htmlFor={`${fieldId}-conflict`}>同名文件</label><select id={`${fieldId}-conflict`} value={conflict} onChange={(event) => setConflict(event.target.value as typeof conflict)}><option value="rename">自动重命名</option><option value="fail">停止下载并提示</option></select></div>
            <div className="download-options-row"><label htmlFor={`${fieldId}-algorithm`}>哈希验证</label><select id={`${fieldId}-algorithm`} value={algorithm} onChange={(event) => setAlgorithm(event.target.value as typeof algorithm)}><option value="none">不验证</option><option value="md5">MD5</option><option value="sha256">SHA-256</option></select></div>
            {algorithm !== "none" && <div className="download-options-row"><label htmlFor={`${fieldId}-hash`}>预期校验值</label><input id={`${fieldId}-hash`} className="mono hash-input" value={hash} onChange={(event) => setHash(event.target.value)} placeholder={`${algorithm === "md5" ? 32 : 64} 位十六进制字符，留空不验证`} spellCheck={false} autoComplete="off" /></div>}
          </>}
          {tab === "download" && <>
            {isHttp && <div className="download-options-row"><label htmlFor={`${fieldId}-connections`}>下载连接</label><select id={`${fieldId}-connections`} value={connections} onChange={(event) => setConnections(event.target.value)}><option value="auto">自动</option><option value="1">单连接</option><option value="2">2 连接</option><option value="4">4 连接</option></select></div>}
            <div className="download-options-row"><label htmlFor={`${fieldId}-limit-mode`}>下载限速</label><div className="download-options-limit">
              <select id={`${fieldId}-limit-mode`} value={limitMode} onChange={(event) => setLimitMode(event.target.value as typeof limitMode)}><option value="inherit">继承默认设置</option><option value="unlimited">不限速</option><option value="bytes_per_second">自定义上限</option></select>
              {limitMode === "bytes_per_second" && <><input id={`${fieldId}-limit`} aria-label="下载速度上限" type="number" min="0.001" step="any" inputMode="decimal" value={limit} onChange={(event) => setLimit(event.target.value)} placeholder="例如 5" /><select aria-label="限速单位" value={unit} onChange={(event) => setUnit(event.target.value)}><option value="1048576">MiB/s</option><option value="1024">KiB/s</option><option value="1">B/s</option></select></>}
            </div></div>
            <TaskProxyFields id={`${fieldId}-proxy`} mode={proxy} address={proxyAddress} onModeChange={setProxy} onAddressChange={setProxyAddress} disabled={locked} />
          </>}
          {tab === "advanced" && (isHttp ? <>
            <HttpRefererField id={`${fieldId}-referer`} value={referer} onChange={setReferer} disabled={locked} />
            <div className="download-options-row"><label htmlFor={`${fieldId}-retries`}>最大重试次数</label><input id={`${fieldId}-retries`} type="number" min="0" max="10" step="1" value={retries} onChange={(event) => { retriesEdited.current = true; setRetries(event.target.value); }} placeholder="留空继承默认设置" /></div>
            <div className="download-options-row"><label htmlFor={`${fieldId}-headers`}>自定义请求头</label><textarea id={`${fieldId}-headers`} className="mono" rows={3} value={headers} onChange={(event) => setHeaders(event.target.value)} placeholder={"Referer: https://example.com\nUser-Agent: bitDLoader"} spellCheck={false} autoComplete="off" /></div>
            <p className="download-options-note">重试次数为 0 时不重试；请求头每行填写一个 Name: Value。</p>
          </> : <p className="download-options-note">BT 高级设置暂未开放。</p>)}
        </fieldset>
      </DownloadOptionsLayout>
      <footer className="dialog-footer">{isHttp && <span><Icon name="shield" size={16} />已有文件不会被覆盖</span>}<div><button type="button" className="button secondary" onClick={onClose} disabled={locked}>取消</button><button type="submit" className="button primary" disabled={locked || !isHttp || !desktopAvailable}><Icon name="download" size={18} />{busy ? "正在创建…" : "开始下载"}</button></div></footer>
    </form>
  </dialog>;
}
