# bitDLoader

bitDLoader 是一个 Tauri 2 + React 19 + TypeScript + Vite 桌面下载器。Tauri 负责桌面壳，React 负责界面，Rust 负责任务模型、下载、诊断和本地存储。

## 当前源码能力

当前源码已经包含：

- HTTP/HTTPS 输入解析、URL 规范化、文件名安全处理和创建请求校验；
- 主页保留链接输入，识别 HTTP/HTTPS 和有效 BT 磁力链后进入对应页面并预填选项弹窗。磁力链识别只用于界面分流，尚未解析 BT 元数据或接入 BT 传输。
- 单连接流式 HTTP 下载、落盘、显式限速、自动重试和 MD5/SHA-256 校验；
- HTTP 403 来源提示与填写入口；高级选项提供独立来源网页（Referer）字段，显式来源在重定向时保留，详见 [docs/HttpAccess.md](docs/HttpAccess.md)；
- 全局代理支持直连、跟随系统和手动 IP:端口；每个任务可使用全局设置或单独指定代理，详见 [docs/Proxy.md](docs/Proxy.md)；
- HTTP 暂停保留可靠断点、强 ETag 校验的单连接续传、取消后从头重试、每任务本地 JSON 历史、分页读取和重启后手动继续；
- 统一下载队列，分组展示正在下载与等待下载；同时下载任务数 1–10、默认 3，支持等待任务右键优先下载、全部暂停和按创建顺序全部继续；
- 右键“导出 → 导出未完成的文件”，另存已可靠保存的 HTTP 数据，保留原任务和断点；不会把残缺文件标记为下载完成，具体边界见 [docs/PartialExport.md](docs/PartialExport.md)；
- 独立诊断记录，包含等待时间、请求重试、HTTP 状态、速度、流量和 confirmed/suspected/unknown findings；
- React 任务列表、信息弹窗、错误详情、速度时间线、紧凑字体设置和 Hugeicons Stroke Rounded 图标；任务卡不再内联保存路径或“下载详情与诊断”入口。信息窗按基本信息、速度与流量、诊断、时间线分页，圆形关闭按钮位于右上角外侧，内容独立滚动。
- React 任务卡支持右键、菜单键/Shift+F10 和“⋯”入口，提供紧凑任务菜单；“信息”打开原生弹窗，集中显示源和保存目录。已完成 HTTP 任务显示实际成品路径，checksum、真实诊断、速度曲线和时间线也在此处；诊断仅在打开信息窗时按 1 秒串行读取，关闭后卸载并停止读取。任务卡与菜单支持暂停/继续，无安全断点时显示原因并保留重新下载入口。
- HTTP 已完成、失败、取消或上次中断的任务可以从头重新下载；已完成任务重新下载时会自动改名并保留原成品。可复制 HTTP 源链接和已有 BT 磁力 URI 到系统剪贴板。
- HTTP failed/cancelled/paused 任务可修改 URL、目录、文件名、冲突策略、限速、代理、重试、headers 和 hash；保存只影响下次下载，不会立即启动。active/completed 任务及 BT 任务只读，并通过 revision 防止并发覆盖。
- HTTP/BT 列表页点击下载直接打开选项窗口；BT 暂未开放实际下载。新建和右键选项的顶部固定两行来源与保存目录，下方分为基本（文件名、同名策略、MD5/SHA-256）、下载（限速、代理）和高级（HTTP 重试、请求头）。设置分为“界面”“下载”“网络”三个 tab，分别提供字体档位、同时下载任务数和全局代理三模式；代理暂不支持 SOCKS5 和认证。
- 删除任务时确认，可勾选“同时删除下载文件？”，默认保留文件；清理失败时保留任务供重试。
- 下载文件独立记录实际路径和文件标识，跨重新下载与目录修改保留；按钮悬停提示采用简短文案。旧任务的兼容范围见 [当前进度](docs/Current.md)。
- 侧边栏“工具”提供紧凑网格卡片；点击“预览下载文件（HTTP/Torrent/Ed2k）”使用系统浏览器打开 [WhatsLink](https://whatslink.info/)。

当前仍未实现 HTTP 分段、BT 元数据解析与传输、Peer 管理、做种和多源下载。现有功能和验证边界见 [docs/Current.md](docs/Current.md)，队列规则及未来 BT 混合调度边界见 [docs/Queue.md](docs/Queue.md)，总体目标见 [docs/Program.md](docs/Program.md)，后续优化方向见 [docs/Optimization.md](docs/Optimization.md)。

## 开发

需要 Node.js、npm、Rust MSVC 工具链、Visual Studio C++ 桌面开发工具及 WebView2。

```powershell
.\run.cmd
```

或直接使用：

```powershell
npm install
npm run tauri dev
```

保存 React 或 CSS 后，Tauri 开发窗口会自动更新 UI。只预览前端时使用 `npm run dev`，但这不能替代桌面环境中的 Rust 通信。

## 构建

```powershell
.\build.cmd
```

也可以使用 `npm run tauri build`。`build.cmd` 负责前端构建、Rust 编译和 Tauri 安装包流程；`cargo build --release` 不能代替前端构建或安装包生成。默认输出位置是 `src-tauri/target/release/bitdloader.exe` 和 `src-tauri/target/release/bundle/`。

脚本会切换到项目根目录，检查 Node.js、npm 和 Cargo；缺少前端依赖时根据 lock 文件选择 `npm ci` 或 `npm install`。支持透传 Tauri 参数，例如 `.\build.cmd --debug`。

缺少 Node.js、npm 或 Cargo 时，脚本会显示错误并等待按键后退出，避免双击时窗口立即关闭。请将相应工具所在目录加入 Windows 用户 PATH；npm 应添加包含 `npm.cmd` 的文件夹路径，而非 `npm.cmd` 文件本身。修改 PATH 后需让启动脚本的进程读取新环境，重新登录 Windows 可确保生效。

## 验证边界

2026-10-26 任务信息分页与外侧关闭按钮仅做源码静态核对及 `git diff --check`，未执行构建、测试、类型检查或桌面验证；下述编译检查为此前记录。

现有 exe、MSI、NSIS 或 dist 产物不保证与最新源码同步。本轮下载队列源码已执行 `cargo fmt`，通过 `cargo check --manifest-path src-tauri/Cargo.toml --locked --offline --tests` 和前端 `tsc --noEmit` 类型检查；检查测试代码可编译不等于运行测试。未执行构建、测试或 GUI 验证，完整下载、诊断、批量操作及队列交互仍待验收。

## 目录

- `src/`：React 界面
- `src-tauri/src/core/`：公共任务模型
- `src-tauri/src/input.rs`：HTTP 输入解析和创建请求校验
- `src-tauri/src/storage.rs`：本地任务历史和恢复状态
- `src-tauri/src/diagnostics.rs`：诊断记录
- `src-tauri/tauri.conf.json`：窗口和打包配置
