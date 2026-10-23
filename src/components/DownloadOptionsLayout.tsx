import { useId, useRef } from "react";
import type { KeyboardEvent, ReactNode } from "react";
import "./DownloadOptionsLayout.css";

export type OptionsTab = "basic" | "download" | "advanced";

const tabs = [["basic", "基本"], ["download", "下载"], ["advanced", "高级"]] as const;

export default function DownloadOptionsLayout({ tab, onTabChange, sourceLabel, sourceId, sourceControl, directoryId, directoryControl, children }: {
  tab: OptionsTab;
  onTabChange: (tab: OptionsTab) => void;
  sourceLabel: string;
  sourceId: string;
  sourceControl: ReactNode;
  directoryId: string;
  directoryControl: ReactNode;
  children: ReactNode;
}) {
  const id = useId();
  const buttons = useRef<Partial<Record<OptionsTab, HTMLButtonElement | null>>>({});

  function switchTab(event: KeyboardEvent<HTMLDivElement>) {
    if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    const index = tabs.findIndex(([key]) => key === tab);
    const nextIndex = event.key === "Home" ? 0 : event.key === "End" ? tabs.length - 1
      : (index + (event.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length;
    const next = tabs[nextIndex][0];
    onTabChange(next);
    buttons.current[next]?.focus();
  }

  return <div className="download-options-layout">
    <div className="download-options-top">
      <div className="download-options-row"><label htmlFor={sourceId}>{sourceLabel}</label><div className="download-options-control">{sourceControl}</div></div>
      <div className="download-options-row"><label htmlFor={directoryId}>保存目录</label><div className="download-options-control">{directoryControl}</div></div>
    </div>
    <div className="dialog-tabs" role="tablist" aria-label="下载选项" onKeyDown={switchTab}>
      {tabs.map(([key, label]) => <button key={key} ref={(element) => { buttons.current[key] = element; }} id={`${id}-tab-${key}`} type="button" role="tab"
        aria-selected={tab === key} aria-controls={`${id}-panel-${key}`} tabIndex={tab === key ? 0 : -1}
        className={tab === key ? "active" : ""} onClick={() => onTabChange(key)}>{label}</button>)}
    </div>
    {tabs.map(([key]) => <div key={key} className="dialog-content download-options-content" id={`${id}-panel-${key}`} role="tabpanel"
      aria-labelledby={`${id}-tab-${key}`} hidden={key !== tab} tabIndex={0}>
      {key === tab ? children : null}
    </div>)}
  </div>;
}
