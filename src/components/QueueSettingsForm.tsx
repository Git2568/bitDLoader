import { useEffect, useId, useRef, useState } from "react";
import type { FormEvent } from "react";
import { desktopAvailable, downloadApi, errorMessage } from "../lib/download-api";

export default function QueueSettingsForm({ disabled, onSavingChange, onSaved }: {
  disabled: boolean;
  onSavingChange: (saving: boolean) => void;
  onSaved: () => void;
}) {
  const id = useId();
  const mounted = useRef(false);
  const submitting = useRef(false);
  const [value, setValue] = useState(3);
  const [loaded, setLoaded] = useState(false);
  const [loading, setLoading] = useState(desktopAvailable);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const [error, setError] = useState("");
  const [attempt, setAttempt] = useState(0);

  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  useEffect(() => {
    if (!desktopAvailable) return;
    let disposed = false;
    setLoading(true); setLoaded(false); setError("");
    downloadApi.getQueueSettings().then((settings) => {
      if (!disposed) { setValue(settings.maxConcurrentDownloads); setLoaded(true); }
    }).catch((cause: unknown) => { if (!disposed) setError(errorMessage(cause)); })
      .finally(() => { if (!disposed) setLoading(false); });
    return () => { disposed = true; };
  }, [attempt]);

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (submitting.current || disabled || !loaded) return;
    submitting.current = true; setSaving(true); onSavingChange(true); setSaved(false); setError("");
    try {
      const settings = await downloadApi.setQueueSettings({ maxConcurrentDownloads: value });
      if (mounted.current) { setValue(settings.maxConcurrentDownloads); setSaved(true); onSaved(); }
    } catch (cause) { if (mounted.current) setError(errorMessage(cause)); }
    finally {
      submitting.current = false;
      if (mounted.current) { setSaving(false); onSavingChange(false); }
    }
  }

  return <form className="settings-network-form" onSubmit={save} aria-busy={loading || saving}>
    <div className="settings-row">
      <label className="settings-label" htmlFor={id}>同时下载任务数</label>
      <select id={id} className="settings-network-control settings-count-control" value={value}
        disabled={disabled || !loaded || loading || saving} onChange={(event) => { setValue(Number(event.currentTarget.value)); setSaved(false); setError(""); }}>
        {Array.from({ length: 10 }, (_, index) => <option key={index + 1} value={index + 1}>{index + 1}</option>)}
      </select>
    </div>
    <p className="settings-note">默认 3 个。调高后立即补入等待任务；调低后等待正在下载的任务结束，不打断下载。</p>
    {!desktopAvailable && <p className="settings-note">当前为浏览器预览，下载设置需在桌面程序中保存。</p>}
    {error && <p className="settings-save-error" role="alert">{error}</p>}
    <div className="settings-network-footer">
      <span className="settings-network-status" role="status">{loading ? "正在读取…" : saving ? "正在保存…" : saved ? "已保存" : ""}</span>
      {desktopAvailable && !loaded && !loading && <button className="settings-network-retry" type="button" onClick={() => setAttempt((current) => current + 1)}>重新读取</button>}
      <button className="settings-network-save" type="submit" disabled={disabled || !loaded || loading || saving}>保存</button>
    </div>
  </form>;
}
