import { useEffect, useId, useRef, useState } from "react";
import type { KeyboardEvent } from "react";
import { formatBytes, taskName } from "../types/task";
import type { TaskSnapshot, TaskStatus } from "../types/task";
import TaskDetails from "./TaskDetails";
import type { TaskInfoTab } from "./TaskDetails";
import Icon from "./Icon";
import HttpAccessHelp from "./HttpAccessHelp";
import "./TaskInfoDialog.css";

const statusLabels: Record<TaskStatus, string> = {
  queued: "等待下载", preparing: "正在连接", downloading: "下载中", pausing: "正在暂停",
  paused: "已暂停", verifying: "正在校验", completed: "已完成", cancelling: "正在取消", cancelled: "已取消", failed: "下载失败",
};

const tabs = [
  ["overview", "基本信息"],
  ["throughput", "速度与流量"],
  ["diagnostics", "诊断"],
  ["timeline", "时间线"],
] as const;

function savedFilePath(task: TaskSnapshot): string | null {
  // The HTTP engine replaces target.name with the actual saved name on completion.
  // Before that point it is only a requested/candidate name, not a saved file.
  if (task.spec.protocol.type !== "http" || task.status !== "completed" || !task.spec.target.name) return null;
  const directory = task.spec.target.directory;
  const separator = directory.includes("\\") ? "\\" : "/";
  return `${directory}${/[\\/]$/.test(directory) ? "" : separator}${task.spec.target.name}`;
}

export default function TaskInfoDialog({ task, editDisabled = false, onEditSource, onClose }: {
  task: TaskSnapshot;
  editDisabled?: boolean;
  onEditSource?: () => void;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const body = useRef<HTMLDivElement>(null);
  const buttons = useRef<Partial<Record<TaskInfoTab, HTMLButtonElement | null>>>({});
  const headingId = useId();
  const tabsId = useId();
  const [tab, setTab] = useState<TaskInfoTab>("overview");
  const protocol = task.spec.protocol;
  const source = protocol.type === "http" ? protocol.url : protocol.source.type === "magnet" ? protocol.source.uri : protocol.source.path;
  const sourceLabel = protocol.type === "http" ? "下载链接" : protocol.source.type === "magnet" ? "磁力链" : "种子文件";
  const actualFile = savedFilePath(task);

  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);

  useEffect(() => {
    if (body.current) body.current.scrollTop = 0;
  }, [tab]);

  function switchTab(event: KeyboardEvent<HTMLDivElement>) {
    if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const index = tabs.findIndex(([key]) => key === tab);
    const nextIndex = event.key === "Home" ? 0 : event.key === "End" ? tabs.length - 1
      : (index + (event.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length;
    const next = tabs[nextIndex][0];
    setTab(next);
    buttons.current[next]?.focus();
  }

  return <dialog ref={dialog} className="task-info-dialog" aria-labelledby={headingId}
    onCancel={(event) => { event.preventDefault(); onClose(); }}>
    <button className="task-info-close" type="button" autoFocus aria-label="关闭任务信息" title="关闭" onClick={onClose}><Icon name="close" size={18} /></button>
    <div className="task-info-frame">
      <header className="task-info-heading"><h2 id={headingId}>任务信息</h2></header>
      <div className="task-info-tabs" role="tablist" aria-label="任务信息分类" onKeyDown={switchTab}>
        {tabs.map(([key, label]) => <button key={key} ref={(element) => { buttons.current[key] = element; }}
          id={`${tabsId}-tab-${key}`} type="button" role="tab" aria-selected={tab === key}
          aria-controls={`${tabsId}-panel-${key}`} tabIndex={tab === key ? 0 : -1} onClick={() => setTab(key)}>{label}</button>)}
      </div>
      <div className="task-info-body" ref={body}>
        <section className="task-info-panel" id={`${tabsId}-panel-overview`} role="tabpanel"
          aria-labelledby={`${tabsId}-tab-overview`} hidden={tab !== "overview"} tabIndex={0}>
          <dl className="task-info-facts">
            <div><dt>任务名称</dt><dd>{taskName(task)}</dd></div>
            <div><dt>当前状态</dt><dd>{statusLabels[task.status]}</dd></div>
            <div><dt>下载进度</dt><dd>{formatBytes(task.progress.completedBytes)}{task.progress.totalBytes !== null ? ` / ${formatBytes(task.progress.totalBytes)}` : " · 总大小未知"}</dd></div>
            <div><dt>{sourceLabel}</dt><dd className="task-info-source">{source}</dd></div>
            <div><dt>保存目录</dt><dd>{task.spec.target.directory}</dd></div>
            {actualFile && <div><dt>已保存文件</dt><dd>{actualFile}</dd></div>}
            {task.spec.checksum && <div><dt>完整性校验</dt><dd>{task.spec.checksum.algorithm === "md5" ? "MD5" : "SHA-256"}{protocol.type === "http" && task.status === "completed" ? " · 校验通过" : " · 已设置"}</dd></div>}
          </dl>
          <HttpAccessHelp task={task} disabled={editDisabled} onEdit={onEditSource} />
        </section>
        <TaskDetails task={task} tab={tab} idPrefix={tabsId} />
      </div>
    </div>
  </dialog>;
}
