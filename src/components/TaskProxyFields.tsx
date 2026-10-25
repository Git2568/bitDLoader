import type { ProxyChoice } from "../types/task";

export default function TaskProxyFields({ id, mode, address, onModeChange, onAddressChange, disabled }: {
  id: string;
  mode: ProxyChoice["type"];
  address: string;
  onModeChange: (mode: ProxyChoice["type"]) => void;
  onAddressChange: (address: string) => void;
  disabled: boolean;
}) {
  return <>
    <div className="download-options-row">
      <label htmlFor={id}>网络代理</label>
      <select id={id} value={mode} disabled={disabled} onChange={(event) => onModeChange(event.target.value as ProxyChoice["type"])}>
        <option value="inherit">使用程序全局代理</option>
        <option value="custom">手动设置代理</option>
        {mode === "direct" && <option value="direct">原设置：无代理直接连接</option>}
        {mode === "profile" && <option value="profile">原代理配置（暂不支持）</option>}
      </select>
    </div>
    {mode === "custom" && <div className="download-options-row">
      <label htmlFor={`${id}-address`}>代理 IP:端口</label>
      <input id={`${id}-address`} type="text" value={address} disabled={disabled}
        onChange={(event) => onAddressChange(event.target.value)} placeholder="127.0.0.1:7890" spellCheck={false} autoComplete="off"
        aria-describedby={`${id}-help`} />
    </div>}
    <p id={`${id}-help`} className="download-options-note">
      {mode === "custom" ? "仅此任务使用该代理。IP:端口默认按 HTTP 代理连接，也可填写 HTTP/HTTPS 代理地址。"
        : mode === "direct" ? "保留此任务原有的直连设置；也可改为使用程序全局代理或手动代理。"
          : "任务开始或继续时读取程序全局代理设置。"}
    </p>
  </>;
}
