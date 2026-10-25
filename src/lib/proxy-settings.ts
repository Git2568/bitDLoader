import type { ProxyChoice } from "../types/task";

export function normalizeProxyAddress(value: string): string {
  const address = value.trim();
  if (!address) throw new Error("请输入代理 IP 和端口，例如 127.0.0.1:7890。");
  if (/[\s\x00-\x1f\x7f]/.test(address)) throw new Error("代理地址不能包含空白或控制字符。");
  const hasScheme = address.includes("://");
  if (!hasScheme && !/:\d+$/.test(address)) throw new Error("请填写代理 IP:端口；IPv6 使用 [地址]:端口。");
  let url: URL;
  try { url = new URL(hasScheme ? address : `http://${address}`); }
  catch { throw new Error("代理 IP 或端口格式无效，端口应为 1 到 65535。"); }
  if (!["http:", "https:"].includes(url.protocol)) throw new Error("代理仅支持 HTTP 或 HTTPS。");
  if (!url.hostname) throw new Error("代理地址缺少 IP 或主机名。");
  if (url.port === "0") throw new Error("代理端口必须为 1 到 65535。");
  if (url.username || url.password) throw new Error("暂不支持带账号密码的代理。");
  if (url.search || url.hash || !["", "/"].includes(url.pathname)) throw new Error("代理地址不能包含路径、查询或片段。");
  return url.href;
}

export function taskProxyChoice(mode: ProxyChoice["type"], address: string): ProxyChoice {
  if (mode === "custom") return { type: "custom", value: normalizeProxyAddress(address) };
  if (mode === "inherit") return { type: "inherit" };
  // Preserve old tasks explicitly set to direct instead of changing their route.
  if (mode === "direct") return { type: "direct" };
  throw new Error("当前版本不支持代理配置 Profile，请改用手动代理。");
}
