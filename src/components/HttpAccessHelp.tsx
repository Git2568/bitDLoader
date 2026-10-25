import { isHttpForbidden, splitHttpHeaders } from "../lib/http-headers";
import type { TaskSnapshot } from "../types/task";
import "./HttpAccessHelp.css";

export default function HttpAccessHelp({ task, disabled = false, onEdit }: {
  task: TaskSnapshot;
  disabled?: boolean;
  onEdit?: () => void;
}) {
  if (task.spec.protocol.type !== "http" || !isHttpForbidden(task.lastError)) return null;
  const hasSource = Boolean(splitHttpHeaders(task.spec.protocol.options.headers).referer.trim());
  const editable = ["failed", "paused", "cancelled"].includes(task.status);
  return <div className="http-access-help">
    <p>{hasSource ? "已设置来源网页，可核对是否为获取链接的网页。" : "可能需要填写获取下载链接的来源网页（Referer）。"}403 也可能与登录状态、链接有效期或站点访问规则有关。</p>
    {editable && onEdit && <button type="button" className="button secondary" disabled={disabled} onClick={onEdit}>
      {hasSource ? "检查来源网页" : "填写来源网页"}
    </button>}
  </div>;
}
