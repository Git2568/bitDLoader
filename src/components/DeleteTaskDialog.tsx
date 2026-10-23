import { useEffect, useId, useRef, useState } from "react";
import { isActive, taskName } from "../types/task";
import type { TaskSnapshot } from "../types/task";
import "./TaskContextMenu.css";

export default function DeleteTaskDialog({ task, busy, error, onClose, onConfirm }: {
  task: TaskSnapshot;
  busy: boolean;
  error: string;
  onClose: () => void;
  onConfirm: (deleteFiles: boolean) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const headingId = useId();
  const descriptionId = useId();
  const [deleteFiles, setDeleteFiles] = useState(false);
  const active = isActive(task.status);
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);

  return <dialog ref={dialog} className="task-delete-dialog" aria-labelledby={headingId} aria-describedby={descriptionId}
    onCancel={(event) => { event.preventDefault(); if (!busy) onClose(); }}>
    <h2 id={headingId}>是否删除任务？</h2>
    <p className="task-delete-name">{taskName(task)}</p>
    <p className="task-delete-description" id={descriptionId}>任务信息和诊断记录将被删除。</p>
    <label className="task-delete-files"><input type="checkbox" checked={deleteFiles} disabled={busy} onChange={(event) => setDeleteFiles(event.target.checked)} /><span>同时删除下载文件？</span></label>
    {active && <p className="task-delete-error" role="status">请先取消下载。</p>}
    {error && <p className="task-delete-error" role="alert">{error}</p>}
    <div className="task-delete-footer">
      <button className="button secondary" type="button" autoFocus disabled={busy} onClick={onClose}>取消</button>
      <button className="button task-delete-confirm" type="button" disabled={busy || active} onClick={() => onConfirm(deleteFiles)}>{busy ? "删除中…" : "删除"}</button>
    </div>
  </dialog>;
}
