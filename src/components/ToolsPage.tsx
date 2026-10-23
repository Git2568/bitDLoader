import { useEffect, useId, useRef, useState } from "react";
import type { MouseEvent } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { desktopAvailable } from "../lib/download-api";
import Icon from "./Icon";
import "./ToolsPage.css";

const tools = [
  {
    id: "download-preview",
    title: "预览下载文件（HTTP/Torrent/Ed2k）",
    description: "通过 WhatsLink 查看下载文件信息。",
    url: "https://whatslink.info/",
    site: "whatslink.info",
  },
];

export default function ToolsPage() {
  const headingId = useId();
  const errorId = useId();
  const mounted = useRef(false);
  const opening = useRef(false);
  const [openingId, setOpeningId] = useState<string | null>(null);
  const [error, setError] = useState("");

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  async function openTool(event: MouseEvent<HTMLAnchorElement>, tool: typeof tools[number]) {
    if (!desktopAvailable) return;
    event.preventDefault();
    if (opening.current) return;
    opening.current = true;
    setOpeningId(tool.id);
    setError("");
    try {
      await openUrl(tool.url);
    } catch {
      if (mounted.current) setError("无法打开浏览器，请重试。");
    } finally {
      opening.current = false;
      if (mounted.current) setOpeningId(null);
    }
  }

  return (
    <section className="tools-page" aria-labelledby={headingId}>
      <div className="page-title tools-page-heading">
        <div>
          <h1 id={headingId}>工具</h1>
          <p>在浏览器中使用常用下载辅助工具。</p>
        </div>
      </div>
      <div className="tools-grid">
        {tools.map((tool) => (
          <a
            key={tool.id}
            className="tool-card"
            href={tool.url}
            target="_blank"
            rel="noopener noreferrer"
            aria-busy={openingId === tool.id}
            aria-disabled={openingId !== null}
            aria-describedby={error ? errorId : undefined}
            onClick={(event) => { void openTool(event, tool); }}
          >
            <span className="tool-card-icon"><Icon name="link" size={22} /></span>
            <span className="tool-card-content">
              <span className="tool-card-title">{tool.title}</span>
              <span className="tool-card-description">{tool.description}</span>
              <span className="tool-card-site">{tool.site}</span>
            </span>
            <Icon name="arrow" size={17} className="tool-card-arrow" />
          </a>
        ))}
      </div>
      {error && <p id={errorId} className="tools-error" role="alert">{error}</p>}
    </section>
  );
}
