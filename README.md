# matrix-setup (Token Matrix 安装助手)

新一代 Token Matrix 极速全量离线安装助手，基于 Tauri 2、Vue 3、TypeScript 与 Rust 构建。

目标是在 **5 分钟以内**（正常环境 **40 ~ 90 秒**）为用户一键离线装好并激活 **CC Switch**、**Orca** 以及已授权的三大编程 Agent（**Codex CLI**、**Claude Code**、**Antigravity CLI**）。

详细架构设计请参阅 [ARCHITECTURE.md](./ARCHITECTURE.md)。

## 核心特性

- **选项 A 单文件全量离线包**：构建期按目标 `OS + CPU 架构` 内嵌全部官方原生制品，安装期零公网二进制下载，彻底摆脱跨国网络超时与 Node.js/npm 环境依赖。
- **Windows 优先的 95% 确定性引擎**：纯 Rust 状态机并发落盘，内置 Windows 运行中 `.exe` 重命名热替换、MSI `1618` 互斥锁等待、`REG_EXPAND_SZ` 注册表 PATH 安全广播与 Linux AppImage 无 FUSE 自动解包。
- **CC Switch 零弹窗静默导入**：直接完成 `~/.cc-switch/cc-switch.db` 与三大客户端 Live 配置的原子落盘及原配置备份，无需用户手动点击导入确认框，安装后立即执行三路并发连接验证。
- **5% Codex CLI 自愈兜底**：彻底移除旧版 Pi 运行时；仅当确定性安装遇到极端环境异常时，原地拉起内置 `Codex CLI` 在隔离沙箱内限时排障，并回交确定性验证器复验。

## 本地开发（macOS / Windows / Linux）

1. 安装依赖并生成本地开发离线包占位清单（免下载大体积二进制即可联调构建）：

```sh
npm install
npm run bundle:stub
```

2. 启动桌面开发窗口：

```sh
npm run tauri dev
```

3. 拉取当前目标平台真实全量离线制品（发布构建用）：

```sh
npm run bundle:prepare -- --target windows-x64
```

## 构建与校验

```sh
npm run build
npm test
cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml
```
