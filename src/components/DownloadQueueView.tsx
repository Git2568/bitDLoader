import type { ReactNode } from "react";
import type { DownloadQueue, TaskSnapshot } from "../types/task";
import Icon from "./Icon";

export default function DownloadQueueView({ queue, ready, busy, onResumeAll, onPauseAll, renderTask }: {
  queue: DownloadQueue;
  ready: boolean;
  busy: boolean;
  onResumeAll: () => void;
  onPauseAll: () => void;
  renderTask: (task: TaskSnapshot, position?: number) => ReactNode;
}) {
  const pausing = queue.running.some((task) => task.status === "pausing");
  const canPause = [...queue.running, ...queue.waiting].some((task) => ["queued", "preparing", "downloading", "verifying"].includes(task.status));
  return <>
    <div className="page-title">
      <div><div className="eyebrow">DOWNLOAD QUEUE</div><h1>下载队列</h1><p>正在下载和等待下载统一管理；暂停后保留进度并离开队列。</p></div>
      <div className="page-actions queue-actions">
        <button className="button secondary" type="button" title="全部继续" disabled={!ready || busy || pausing} onClick={onResumeAll}><Icon name="play" size={17} />全部继续</button>
        <button className="button secondary" type="button" title="全部暂停" disabled={!ready || busy || !canPause} onClick={onPauseAll}><Icon name="pause" size={17} />全部暂停</button>
      </div>
    </div>
    <section className="task-list-section queue-section" aria-label="正在下载">
      <div className="list-heading"><span>正在下载 · {queue.running.length}</span><span>同时下载上限 {queue.maxConcurrentDownloads} 个</span></div>
      {queue.running.length ? <div className="task-list">{queue.running.map((task) => renderTask(task))}</div> : <p className="queue-empty">当前没有正在下载的任务。</p>}
    </section>
    <section className="task-list-section queue-section" aria-label="等待下载">
      <div className="list-heading"><span>等待下载 · {queue.waiting.length}</span><span>右键选择“优先下载”可移至队首</span></div>
      {queue.waiting.length ? <div className="task-list">{queue.waiting.map((task, index) => renderTask(task, index + 1))}</div> : <p className="queue-empty">当前没有等待下载的任务。</p>}
    </section>
    <p className="list-footnote"><Icon name="info" size={14} />全部继续按创建顺序加入可继续的任务；已完成、已取消及无法安全续传的任务不会重新下载。</p>
  </>;
}
