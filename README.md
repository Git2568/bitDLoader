# bitDLoader

Tauri 2 + React + TypeScript + Vite 桌面应用基础框架。
当前保留官方 React 调用 Rust 的 greet 通信示例，尚未接入下载引擎。

## 开发

需要 Node.js（22.12+ 或兼容的新版本）、npm、Rust MSVC、Visual Studio C++ 桌面开发工具及 WebView2。

```powershell
npm install
npm run tauri dev
```

首次启动会通过 Cargo 下载并编译 Rust 依赖。桌面窗口中的 Greet 按钮用于测试 React 与 Rust 通信。

```powershell
npm run dev          # 仅预览前端，Rust 通信需要桌面运行环境
npm run build        # TypeScript 检查和前端构建
cargo check --manifest-path src-tauri/Cargo.toml
npm run tauri build  # 构建桌面应用和安装包
```

使用 fnm 时，若终端找不到 npm，请先运行 fnm use 24.4.1（或本机兼容版本）。

## 目录

- src/：React 界面
- public/：静态资源
- src-tauri/src/：Rust 后端
- src-tauri/tauri.conf.json：窗口和打包配置
- src-tauri/capabilities/：Tauri 权限配置

前端依赖由 npm 管理，Rust 依赖由 Cargo 管理，无需全局安装 Tauri CLI。
