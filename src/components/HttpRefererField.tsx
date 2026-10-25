export default function HttpRefererField({ id, value, onChange, disabled }: {
  id: string;
  value: string;
  onChange: (value: string) => void;
  disabled: boolean;
}) {
  return <div className="download-options-row">
    <label htmlFor={id}>来源网页</label>
    <div className="download-options-control">
      <input id={id} type="url" value={value} disabled={disabled} onChange={(event) => onChange(event.target.value)}
        placeholder="https://example.com/watch" spellCheck={false} autoComplete="off" aria-describedby={`${id}-hint`} />
      <p id={`${id}-hint`} className="download-options-note">可选，填写获取下载链接的网页地址，作为 Referer 发送。部分站点用它检查下载来源。</p>
    </div>
  </div>;
}
