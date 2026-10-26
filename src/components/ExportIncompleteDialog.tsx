import { useEffect, useId, useRef } from "react";
import { canExportIncomplete, formatBytes, isActive, taskName } from "../types/task";
import type { TaskSnapshot } from "../types/task";
import "./TaskContextMenu.css";

export default function ExportIncompleteDialog({ task, busy, error, onClose, onConfirm }: {
  task: TaskSnapshot;
  busy: boolean;
  error: string;
  onClose: () => void;
  onConfirm: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const headingId = useId();
  const descriptionId = useId();
  const downloaded = Math.max(task.progress.completedBytes, task.resume?.durableBytes ?? 0);
  const remaining = task.progress.totalBytes === null ? null : Math.max(0, task.progress.totalBytes - downloaded);
  const exportable = task.resume?.exportableBytes;
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);
  return <dialog ref={dialog} className="task-delete-dialog task-export-dialog" aria-labelledby={headingId} aria-describedby={descriptionId}
    onCancel={(event) => { event.preventDefault(); if (!busy) onClose(); }}>
    <h2 id={headingId}>导出未完成的文件</h2>
    <p className="task-delete-name">{taskName(task)}</p>
    <p className="task-export-progress">当前已下载 {formatBytes(downloaded)} · 尚缺 {remaining === null ? "未知" : formatBytes(remaining)}</p>
    <p className="task-delete-description" id={descriptionId}>
      {isActive(task.status) ? "选择保存位置后会先暂停任务，再另存已保存的数据。" : "将已保存的数据另存一份。"}
      原任务和断点保留，导出文件可能不完整或无法打开，不代表完整性校验通过。
    </p>
    <p className="task-delete-description task-export-note">仅导出从文件开头连续保存的可靠数据，分段中间的空缺不会导出。{exportable != null && !isActive(task.status) ? `当前可导出 ${formatBytes(exportable)}。` : "实际大小以暂停后的可靠记录为准。"}请选择新文件名，同名文件不会覆盖。</p>
    {!canExportIncomplete(task) && <p className="task-delete-error" role="status">任务已完成或没有可导出的连续数据。</p>}
    {error && <p className="task-delete-error" role="alert">{error}</p>}
    <div className="task-delete-footer">
      <button className="button secondary" type="button" autoFocus disabled={busy} onClick={onClose}>取消</button>
      <button className="button primary" type="button" disabled={busy || !canExportIncomplete(task)} onClick={onConfirm}>{busy ? "正在导出…" : "选择位置并导出"}</button>
    </div>
  </dialog>;
}
