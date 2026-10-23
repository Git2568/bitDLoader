import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { isActive, taskName } from "../types/task";
import type { TaskSnapshot } from "../types/task";
import "./TaskContextMenu.css";

export type TaskAction = "cancel" | "retry" | "copySource" | "info" | "options" | "delete" | "openDirectory";
export interface TaskMenuAnchor { x: number; y: number }

export default function TaskContextMenu({ task, busy, anchor, onAction, onClose }: {
  task: TaskSnapshot;
  busy: boolean;
  anchor: TaskMenuAnchor;
  onAction: (action: TaskAction, task: TaskSnapshot) => void;
  onClose: (restoreFocus?: boolean) => void;
}) {
  const menu = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState<TaskMenuAnchor | null>(null);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  const canCancel = ["queued", "preparing", "downloading", "verifying"].includes(task.status);
  const isHttp = task.spec.protocol.type === "http";
  const canRestart = isHttp && ["completed", "failed", "cancelled", "paused"].includes(task.status);
  const canCopy = isHttp || (task.spec.protocol.type === "bt" && task.spec.protocol.source.type === "magnet");
  const editable = isHttp && ["failed", "cancelled", "paused"].includes(task.status);

  useLayoutEffect(() => {
    const element = menu.current;
    if (!element) return;
    const bounds = element.getBoundingClientRect();
    const viewport = window.visualViewport;
    const offsetX = viewport?.offsetLeft ?? 0;
    const offsetY = viewport?.offsetTop ?? 0;
    const width = viewport?.width ?? window.innerWidth;
    const height = viewport?.height ?? window.innerHeight;
    const margin = 6;
    const next = {
      x: Math.max(offsetX + margin, Math.min(anchor.x, offsetX + width - bounds.width - margin)),
      y: Math.max(offsetY + margin, Math.min(anchor.y, offsetY + height - bounds.height - margin)),
    };
    setPosition((current) => current !== null && current.x === next.x && current.y === next.y ? current : next);
  }, [anchor.x, anchor.y, task.status, task.spec.protocol.type, busy]);

  useLayoutEffect(() => {
    if (!position) return;
    const element = menu.current;
    const enabled = element?.querySelector<HTMLButtonElement>("button:not(:disabled)");
    (enabled ?? element)?.focus({ preventScroll: true });
  }, [position, task.id]);

  useEffect(() => {
    function outside(event: PointerEvent) {
      if (!menu.current?.contains(event.target as Node)) closeRef.current(false);
    }
    function scrolled(event: Event) {
      if (!menu.current?.contains(event.target as Node)) closeRef.current(true);
    }
    function changed() { closeRef.current(true); }
    document.addEventListener("pointerdown", outside, true);
    window.addEventListener("scroll", scrolled, true);
    window.addEventListener("resize", changed);
    window.addEventListener("blur", changed);
    window.visualViewport?.addEventListener("resize", changed);
    window.visualViewport?.addEventListener("scroll", changed);
    return () => {
      document.removeEventListener("pointerdown", outside, true);
      window.removeEventListener("scroll", scrolled, true);
      window.removeEventListener("resize", changed);
      window.removeEventListener("blur", changed);
      window.visualViewport?.removeEventListener("resize", changed);
      window.visualViewport?.removeEventListener("scroll", changed);
    };
  }, [task.id, anchor.x, anchor.y]);

  useEffect(() => {
    const element = menu.current;
    const focused = document.activeElement;
    if (element && (focused === document.body || (element.contains(focused) && focused instanceof HTMLButtonElement && focused.disabled))) {
      (element.querySelector<HTMLButtonElement>("button:not(:disabled)") ?? element).focus({ preventScroll: true });
    }
  }, [task.status, busy]);

  function keyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (event.key === "Escape" || event.key === "Tab") {
      event.preventDefault(); event.stopPropagation(); onClose(true); return;
    }
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const buttons = Array.from(menu.current?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? []);
    if (!buttons.length) return;
    const index = buttons.findIndex((button) => button === document.activeElement);
    const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
      : event.key === "ArrowDown" ? (index + 1) % buttons.length : (index - 1 + buttons.length) % buttons.length;
    buttons[next].focus({ preventScroll: true });
  }

  function execute(action: TaskAction) {
    // Let a dialog take focus directly instead of restoring focus behind it.
    onClose(action !== "info" && action !== "options" && action !== "delete");
    onAction(action, task);
  }

  return createPortal(<div ref={menu} className="task-context-menu" role="menu" aria-label={`${taskName(task)} 的操作`} tabIndex={-1}
    style={{ left: position?.x ?? anchor.x, top: position?.y ?? anchor.y, visibility: position ? "visible" : "hidden" }}
    onKeyDown={keyDown} onContextMenu={(event) => event.preventDefault()}>
    <button type="button" role="menuitem" disabled><span>暂停</span><small>暂不支持</small></button>
    <button type="button" role="menuitem" disabled={busy || !canCancel} onClick={() => execute("cancel")} title={!canCancel ? "当前无法取消" : undefined}>取消下载</button>
    <button type="button" role="menuitem" disabled={busy || !canRestart} onClick={() => execute("retry")} title={!isHttp ? "暂不支持 BT 下载" : !canRestart ? "请先取消下载" : undefined}>重新下载</button>
    <div className="task-context-separator" role="separator" />
    <button type="button" role="menuitem" disabled={!canCopy} onClick={() => execute("copySource")} title={!canCopy ? "暂无磁力链" : undefined}>{isHttp ? "拷贝源下载链接" : "拷贝 BT 磁力链"}</button>
    <button type="button" role="menuitem" onClick={() => execute("info")}>信息</button>
    <button type="button" role="menuitem" onClick={() => execute("options")} title={editable && !busy ? "编辑选项" : "查看选项"}><span>选项</span>{(!editable || busy) && <small>只读</small>}</button>
    <div className="task-context-separator" role="separator" />
    <button type="button" role="menuitem" className="task-context-delete" disabled={busy || isActive(task.status)} onClick={() => execute("delete")} title={isActive(task.status) ? "请先取消下载" : undefined}>删除</button>
  </div>, document.body);
}
