import type { HttpHeader, TaskError } from "../types/task";

export class HttpHeadersError extends Error {
  readonly field: "referer" | "headers";

  constructor(message: string, field: "referer" | "headers") {
    super(message);
    this.field = field;
  }
}

export function splitHttpHeaders(headers: readonly HttpHeader[]) {
  let referer = "";
  let found = false;
  const custom: string[] = [];
  for (const header of headers) {
    if (header.name.toLowerCase() === "referer" && !found) {
      referer = header.value;
      found = true;
    } else {
      custom.push(`${header.name}: ${header.value}`);
    }
  }
  return { referer, custom: custom.join("\n") };
}

function normalizeReferer(value: string): string {
  if (/[\x00-\x1f\x7f]/.test(value)) {
    throw new HttpHeadersError("来源网页不能包含换行或控制字符。", "referer");
  }
  try {
    const url = new URL(value.trim());
    if (!["http:", "https:"].includes(url.protocol) || !url.hostname) throw new Error();
    if (url.username || url.password) {
      throw new HttpHeadersError("来源网页不能包含账号密码。", "referer");
    }
    // Fragments describe a location within a page and are not sent in Referer.
    url.hash = "";
    return url.href;
  } catch (cause) {
    if (cause instanceof HttpHeadersError) throw cause;
    throw new HttpHeadersError("请输入有效的 HTTP 或 HTTPS 来源网页地址。", "referer");
  }
}

/** Keep Referer in the existing header model; never guess a parent domain. */
export function parseHttpHeaders(text: string, sourcePage: string): HttpHeader[] {
  const headers: HttpHeader[] = [];
  const reserved = new Set([
    "range", "if-range", "if-match", "if-none-match", "if-modified-since", "if-unmodified-since",
    "host", "content-length", "transfer-encoding", "accept-encoding",
  ]);
  let hasReferer = false;
  if (sourcePage.trim()) {
    headers.push({ name: "Referer", value: normalizeReferer(sourcePage) });
    hasReferer = true;
  }
  for (const [index, line] of text.split(/\r?\n/).entries()) {
    if (!line.trim()) continue;
    const colon = line.indexOf(":");
    const name = line.slice(0, colon).trim();
    let value = line.slice(colon + 1).trim();
    if (colon < 1 || !/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(name) || /[\x00-\x08\x0a-\x1f\x7f]/.test(value)) {
      throw new HttpHeadersError(`第 ${index + 1} 行请求头格式有误，请使用 Name: Value。`, "headers");
    }
    if (reserved.has(name.toLowerCase())) {
      throw new HttpHeadersError(`请求头 ${name} 由下载引擎管理，请移除该项。`, "headers");
    }
    if (name.toLowerCase() === "referer") {
      if (hasReferer) {
        throw new HttpHeadersError("来源网页（Referer）已填写，请移除自定义请求头中重复的 Referer。", "headers");
      }
      try { value = normalizeReferer(value); }
      catch (cause) {
        throw new HttpHeadersError(cause instanceof Error ? cause.message : "来源请求头无效。", "headers");
      }
      hasReferer = true;
    }
    headers.push({ name, value });
  }
  const encoder = new TextEncoder();
  const bytes = headers.reduce((sum, header) => sum + encoder.encode(header.name).length + encoder.encode(header.value).length, 0);
  if (headers.length > 64 || bytes > 32768) {
    throw new HttpHeadersError("请求头最多 64 项，总大小不能超过 32 KiB（包含来源网页）。", "headers");
  }
  return headers;
}

export function isHttpForbidden(error: TaskError | null | undefined): boolean {
  // Existing task/diagnostic JSON may still contain the old integrity classification.
  return Boolean(error && (error.code === "http_forbidden" || /\bHTTP\s+403\b/i.test(error.message)));
}
