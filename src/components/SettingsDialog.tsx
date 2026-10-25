import { useEffect, useId, useRef, useState } from "react";
import type { FormEvent, KeyboardEvent } from "react";
import { desktopAvailable, downloadApi, errorMessage } from "../lib/download-api";
import { normalizeProxyAddress } from "../lib/proxy-settings";
import { FONT_SIZE_OPTIONS } from "../lib/ui-preferences";
import type { FontSize } from "../lib/ui-preferences";
import type { GlobalProxySettings } from "../types/task";
import Icon from "./Icon";
import QueueSettingsForm from "./QueueSettingsForm";
import "./SettingsDialog.css";

const SETTINGS_TABS = [{ value: "interface", label: "界面" }, { value: "downloads", label: "下载" }, { value: "network", label: "网络" }] as const;
type SettingsTab = typeof SETTINGS_TABS[number]["value"];

export default function SettingsDialog({ fontSize, onFontSizeChange, saveError, onClose, onQueueSaved }: {
  fontSize: FontSize;
  onFontSizeChange: (value: FontSize) => void;
  saveError: string;
  onClose: () => void;
  onQueueSaved: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const mounted = useRef(false);
  const submitting = useRef(false);
  const tabButtons = useRef<Array<HTMLButtonElement | null>>([]);
  const headingId = useId();
  const sliderId = useId();
  const tabsId = useId();
  const proxyId = useId();
  const [tab, setTab] = useState<SettingsTab>("interface");
  const [proxy, setProxy] = useState<GlobalProxySettings>({ mode: "system", address: "" });
  const [proxyLoaded, setProxyLoaded] = useState(false);
  const [proxyLoading, setProxyLoading] = useState(desktopAvailable);
  const [proxySaving, setProxySaving] = useState(false);
  const [proxyError, setProxyError] = useState("");
  const [proxySaved, setProxySaved] = useState(false);
  const [queueSaving, setQueueSaving] = useState(false);
  const [loadAttempt, setLoadAttempt] = useState(0);
  const currentIndex = FONT_SIZE_OPTIONS.findIndex((option) => option.value === fontSize);
  const currentLabel = FONT_SIZE_OPTIONS[currentIndex].label;
  const proxyDisabled = !desktopAvailable || !proxyLoaded || proxyLoading || proxySaving || queueSaving;

  useEffect(() => {
    mounted.current = true;
    const element = dialog.current;
    element?.showModal();
    return () => {
      mounted.current = false;
      element?.close();
    };
  }, []);

  useEffect(() => {
    if (!desktopAvailable) return;
    let disposed = false;
    setProxyLoading(true);
    setProxyLoaded(false);
    setProxyError("");
    setProxySaved(false);
    downloadApi.getGlobalProxy().then((settings) => {
      if (disposed) return;
      setProxy(settings);
      setProxyLoaded(true);
    }).catch((cause: unknown) => {
      if (!disposed) setProxyError(errorMessage(cause));
    }).finally(() => {
      if (!disposed) setProxyLoading(false);
    });
    return () => { disposed = true; };
  }, [loadAttempt]);

  function close() {
    if (!submitting.current && !queueSaving) onClose();
  }

  function selectTab(event: KeyboardEvent<HTMLButtonElement>, index: number) {
    let next: number;
    switch (event.key) {
      case "ArrowRight": next = (index + 1) % SETTINGS_TABS.length; break;
      case "ArrowLeft": next = (index + SETTINGS_TABS.length - 1) % SETTINGS_TABS.length; break;
      case "Home": next = 0; break;
      case "End": next = SETTINGS_TABS.length - 1; break;
      default: return;
    }
    event.preventDefault();
    setTab(SETTINGS_TABS[next].value);
    tabButtons.current[next]?.focus();
  }

  function changeProxy(settings: GlobalProxySettings) {
    setProxy(settings);
    setProxyError("");
    setProxySaved(false);
  }

  async function saveProxy(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (submitting.current || proxyDisabled) return;
    setProxyError("");
    setProxySaved(false);
    const settings = { ...proxy, address: proxy.address.trim() };
    if (settings.mode === "custom") {
      try {
        settings.address = normalizeProxyAddress(settings.address);
      } catch (cause) {
        setProxyError(errorMessage(cause));
        document.getElementById(`${proxyId}-address`)?.focus();
        return;
      }
    }
    submitting.current = true;
    setProxySaving(true);
    try {
      const saved = await downloadApi.setGlobalProxy(settings);
      if (!mounted.current) return;
      setProxy(saved);
      setProxySaved(true);
    } catch (cause) {
      if (mounted.current) setProxyError(errorMessage(cause));
    } finally {
      submitting.current = false;
      if (mounted.current) setProxySaving(false);
    }
  }

  return <dialog
    ref={dialog}
    className="settings-dialog"
    aria-labelledby={headingId}
    onCancel={(event) => { event.preventDefault(); close(); }}
  >
    <header className="settings-header">
      <h2 id={headingId}>设置</h2>
      <button className="icon-button settings-close" type="button" aria-label="关闭设置" title={proxySaving || queueSaving ? "正在保存" : "关闭设置"} disabled={proxySaving || queueSaving} onClick={close}><Icon name="close" size={20} /></button>
    </header>
    <div className="settings-tabs" role="tablist" aria-label="设置分类">
      {SETTINGS_TABS.map((item, index) => <button
        key={item.value}
        ref={(element) => { tabButtons.current[index] = element; }}
        id={`${tabsId}-tab-${item.value}`}
        className="settings-tab"
        type="button"
        role="tab"
        aria-selected={tab === item.value}
        aria-controls={`${tabsId}-panel-${item.value}`}
        tabIndex={tab === item.value ? 0 : -1}
        onClick={() => setTab(item.value)}
        onKeyDown={(event) => selectTab(event, index)}
      >{item.label}</button>)}
    </div>
    <div
      id={`${tabsId}-panel-interface`}
      className="settings-content"
      role="tabpanel"
      tabIndex={0}
      aria-labelledby={`${tabsId}-tab-interface`}
      hidden={tab !== "interface"}
    >
      <div className="settings-row">
        <label className="settings-label" htmlFor={sliderId}>字体大小</label>
        <div className="font-size-control">
          <input
            id={sliderId}
            className="font-size-slider"
            type="range"
            min={0}
            max={FONT_SIZE_OPTIONS.length - 1}
            step={1}
            value={currentIndex}
            aria-valuetext={currentLabel}
            onChange={(event) => {
              const option = FONT_SIZE_OPTIONS[Number(event.currentTarget.value)];
              if (option) onFontSizeChange(option.value);
            }}
          />
          <div className="font-size-stops" aria-hidden="true">
            {FONT_SIZE_OPTIONS.map((option, index) => <span
              key={option.value}
              className={`font-size-stop ${fontSize === option.value ? "is-selected" : ""}`}
              style={{ left: `${index / (FONT_SIZE_OPTIONS.length - 1) * 100}%` }}
            >{option.label}</span>)}
          </div>
        </div>
      </div>
      {saveError && <p className="settings-save-error" role="status">{saveError}</p>}
    </div>
    <div id={`${tabsId}-panel-downloads`} className="settings-content" role="tabpanel" tabIndex={0}
      aria-labelledby={`${tabsId}-tab-downloads`} hidden={tab !== "downloads"}>
      <QueueSettingsForm disabled={proxySaving} onSavingChange={setQueueSaving} onSaved={onQueueSaved} />
    </div>
    <div
      id={`${tabsId}-panel-network`}
      className="settings-content"
      role="tabpanel"
      tabIndex={0}
      aria-labelledby={`${tabsId}-tab-network`}
      hidden={tab !== "network"}
    >
      <form className="settings-network-form" onSubmit={saveProxy} noValidate aria-busy={proxyLoading || proxySaving}>
        <div className="settings-row">
          <label className="settings-label" htmlFor={`${proxyId}-mode`}>全局代理</label>
          <select
            id={`${proxyId}-mode`}
            className="settings-network-control"
            value={proxy.mode}
            disabled={proxyDisabled}
            onChange={(event) => changeProxy({ ...proxy, mode: event.currentTarget.value as GlobalProxySettings["mode"] })}
          >
            <option value="direct">无代理直接连接</option>
            <option value="system">跟随系统代理</option>
            <option value="custom">手动设置代理</option>
          </select>
        </div>
        {proxy.mode === "custom" && <div className="settings-row">
          <label className="settings-label" htmlFor={`${proxyId}-address`}>代理 IP:端口</label>
          <input
            id={`${proxyId}-address`}
            className="settings-network-control"
            type="text"
            placeholder="127.0.0.1:7890"
            value={proxy.address}
            disabled={proxyDisabled}
            spellCheck={false}
            autoComplete="off"
            aria-describedby={`${proxyId}-help`}
            onChange={(event) => changeProxy({ ...proxy, address: event.currentTarget.value })}
          />
        </div>}
        <p id={`${proxyId}-help`} className="settings-note">任务选择“使用程序全局代理”时生效，正在下载的任务保持原设置。手动填写 IP:端口默认使用 HTTP 代理，也可填写 HTTP/HTTPS 地址。</p>
        {!desktopAvailable && <p className="settings-note">当前为浏览器预览，网络设置需在桌面程序中保存。</p>}
        {proxyError && <p className="settings-save-error" role="alert">{proxyError}</p>}
        <div className="settings-network-footer">
          <span className="settings-network-status" role="status">
            {proxyLoading ? "正在读取…" : proxySaving ? "正在保存…" : proxySaved ? "已保存" : ""}
          </span>
          {desktopAvailable && !proxyLoaded && !proxyLoading && <button
            className="settings-network-retry"
            type="button"
            onClick={() => setLoadAttempt((attempt) => attempt + 1)}
          >重新读取</button>}
          <button className="settings-network-save" type="submit" disabled={proxyDisabled}>保存</button>
        </div>
      </form>
    </div>
  </dialog>;
}
