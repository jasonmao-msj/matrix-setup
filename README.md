# matrix-setup (Token Matrix 安装助手)

新一代 Token Matrix 极速全量离线安装助手，基于 Tauri 2、Vue 3、TypeScript 与 Rust 构建。

目标是在 **5 分钟以内**（正常环境 **40 ~ 90 秒**）为用户一键离线装好并激活 **CC Switch**、**Orca** 以及已授权的三大编程 Agent（**Codex CLI**、**Claude Code**、**Antigravity CLI**）。

详细架构设计请参阅 [ARCHITECTURE.md](./ARCHITECTURE.md)。

## 核心特性

- **选项 A 单文件全量离线包**：构建期按目标 `OS + CPU 架构` 内嵌全部官方原生制品，安装期零公网二进制下载，彻底摆脱跨国网络超时与 Node.js/npm 环境依赖。
- **纯确定性 Key 鉴权与动态模型规划**：直连 `GET /v1/models` 校验 API Key 并区分无效密钥、权限不足与额度耗尽；按 `(family, tools)` 自动规划本次已授权的编程 Agent 与首选旗舰模型，未授权 Agent 自动标记为 `skipped`。
- **Windows 优先的 95% 确定性引擎**：纯 Rust 状态机并发落盘，内置 Windows 注册表 `Uninstall` + `version.dll` PE 真实文件版本检测（低于 `minimumVersion` 时自动离线覆盖升级，排除 Windows SDK 同名 MSI `Orca.exe`）、运行中 `.exe` 重命名热替换、MSI `Global\_MSIExecute` 互斥锁等待、`REG_EXPAND_SZ` 注册表 PATH 安全广播，以及启动 Orca 时实时组装最新完整 `PATH`。
- **CC Switch 零弹窗静默导入与代理保护**：直接完成 `~/.cc-switch/cc-switch.db` 与三大客户端 Live 配置的原子落盘及原配置备份（`.orig`），自动检测 CC Switch 运行态与 `PROXY_MANAGED` 本地代理接管占位符（运行中代理接管安全拦截，异常退出的孤儿占位符自动隔离自愈），无需手动点击导入确认框。
- **5% Codex CLI 自愈兜底与脱敏反馈闭环**：彻底移除旧版 Pi 运行时；仅当确定性安装遇到极端环境异常时，原地拉起内置 `Codex CLI` 在隔离沙箱内限时排障并回交确定性验证器复验。全程脱敏持久化本地 `<appData>/logs/setup.log`（2 MiB 双文件滚动），支持一键通过 `POST /v1/feedback` 上报含自愈摘要的诊断反馈并获取回执单号。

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

3. 拉取当前目标平台真实全量离线制品并构建单文件安装包（发布构建用）：

```sh
npm run bundle:prepare -- --target windows-x64
npm run tauri -- build --target x86_64-pc-windows-msvc --bundles nsis -- --locked
```

4. 全量离线打包与端到端验收流水线（GitHub Actions）：
   - 日常门禁：`.github/workflows/ci.yml`（Windows / macOS / Linux 编译与单元测试）。
   - 全量离线安装包构建与 `< 5 分钟` 真机三路探针验收：`.github/workflows/offline-bundle.yml`（优先构建 Windows x64 单文件 NSIS `.exe` 与 macOS `.dmg`，通过 `scripts/e2e-verify-installer.mjs` 验证 5 大内嵌制品摘要、静默安装、零弹窗配置落盘、三路并发探针及 `logs/setup.log` 零密钥泄露）。

## 构建与校验

```sh
npm run build
npm test
cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml
```
