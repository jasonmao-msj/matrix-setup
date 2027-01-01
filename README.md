# matrix-setup（Token Matrix 安装助手）

基于 Tauri 2、Vue 3、TypeScript 与 Rust 构建的 Token Matrix 桌面安装助手。当前保障目标平台为 **Windows（`x64` / `arm64`，最高优先级）**、**macOS（`arm64` / `x64`）** 与 **Linux（`x64` / `arm64` `.deb`）**。

目标是在 **5 分钟以内**（常规环境 **40 ~ 90 秒**）为用户一键装齐并激活 **CC Switch**、必装工作台 **Orca**，以及当前账号已授权的四大编程 Agent（**Codex CLI**、**Claude Code**、**Antigravity CLI**、**Grok Build**）。

详细架构见 [ARCHITECTURE.md](./ARCHITECTURE.md)，测试与验收规范见 [TESTING.md](./TESTING.md)，官网与发版对接契约见 [docs/website-release-integration.md](./docs/website-release-integration.md)。

## 核心能力

- **默认极速瘦包（`thin`）+ 可选全量离线包（`offline`）**：默认分发约 5 ~ 10 MB 瘦安装包，面向 6 大官方原生制品（`CC Switch`、`Orca`、`Codex CLI`、`Claude Code`、`Antigravity CLI`、`Grok Build`，版本与最低下限统一以 `scripts/bundle-catalog.json` 为准），按需从国内 COS 加速源、官网镜像或上游并发分片拉取预压缩原生制品，执行传输流与解压后二进制双重 SHA-256 校验并落盘本地组件缓存（重装零重复流量）；同时保留 `--mode offline` 单文件全量离线封装模式。
- **账号直登、Deep Link、余额校验与动态模型规划**：支持邮箱密码 + 2FA 登录、API Key 粘贴连接及官网 `tokenmatrix://connect?key=...` 单实例唤起；结合 `GET /api/installer/balance`（¥10 最低安装门槛校验）、`GET /api/installer/config` 与 `GET /v1/models` 动态规划授权 Agent、6 档精选模型及网关 `clientConstraints` 最低版本要求，未授权组件自动标记 `skipped`；首次安装探针通过网关直免扣豁免并隔离记录至 `consumer_payg_probe_logs`，模型钱包余额与 C 端用量零变动。
- **内嵌 Orca 钱包插件离线安装与零登录只读交接**：内置官方 `token-matrix-orca-wallet` 精简离线包，安装 Orca 后自动释放至 `~/.token-matrix/orca-wallet-plugin/current`、对旧版或共存 `jasonmao-msj.wallet` 自动去重升级并通过 fail-closed 权限白名单审批；同时经 `POST /api/plugin/oauth/exchange-installer` 换发绑定 `keyFingerprint` 的 `wallet:read` 只读凭据实现首次零登录认领与退登/切号即时销毁，绝不向插件传递模型 API Key。
- **Windows 优先的确定性安装内核**：
  - 对齐各 CLI 官方标准落盘目录（`~/.local/bin` 与 Windows `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`，自动迁移清理 `v0.1 ~ v0.4.2` 旧版私有目录），拒绝复用 npm `.cmd`/`.ps1` 脚本包装器或缺失伴随文件的残缺安装。
  - 内置 Windows 注册表 `Uninstall`（`DisplayVersion` / `UninstallString`）+ `version.dll` PE + `resources/bin/orca.exe --version` 综合版本识别（兼容 Orca `1.4.314+` PE 版本截断为 `1.4.0` 并排除 Microsoft SDK 同名 `Orca.exe`）、运行中 `.exe` 重命名热替换（`.old.<ts>.exe`）、MSI `Global\_MSIExecute`（1618）互斥锁等待、`REG_EXPAND_SZ` 用户 `Path` 无损广播，以及 macOS 静默挂载 `.dmg`（`hdiutil` + `ditto`）提取 `.app`、清除 `com.apple.quarantine` 隔离属性与非管理员 `~/Applications` 自动降级。
- **CC Switch 零弹窗落盘与配置往返切换**：单事务同步写入 `~/.cc-switch/cc-switch.db` 与四端客户端 Live 配置（兼容 `claudeConfigDir` / `codexConfigDir` / `agyConfigDir` / `grokConfigDir` 自定义目录覆写），自动识别运行中 `PROXY_MANAGED` 本地代理拦截并自愈异常残留的孤儿代理占位符；备份用户原配置，支持在界面内随时切换 `Token Matrix` / 原始供应商配置或一键恢复。
- **统一本地媒体 MCP（`tm-media`）**：自动为已授权的 Codex CLI、Claude Code、Antigravity CLI 与 Grok Build 注册同一个本地 stdio MCP 服务，在 Orca 中通过这些 CLI 使用支持工具调用的模型时，可按需查询当前账号可用的图片、视频、语音合成、3D 与增强服务。每次调用只用当前客户端选中的账号，扩展模型按账号逐次核验，未开放时仅提供经典模型。旧版用户在新版安装助手中完成同步后，重启已打开的 Orca 即可加载新注册。默认只声明一个 `media` 工具，先展示主站人民币报价或经典模型估价，取得用户同意后提交。若提交时原报价已失效，须核实原单，重新报价并再次确认。结果保存到本地并返回可点击的链接。恢复原配置时一并移除 MCP 注册。
- **多 CLI 顺位 AI 自愈与原位交互式「AI 修复」**：确定性步骤异常或用户主动发起常驻「AI 修复」时，按 `Codex CLI → Claude Code → Antigravity CLI` 顺位在隔离沙箱内结合服务端 `REPAIR_SKILL.md` 限时排障（支持附带最多 3 张 / 单张 ≤ 2 MiB 截图、中途补充说明与交互确认），排障结束后强制交回确定性四关验证器独立复验。
- **应用内静默升级与脱敏反馈闭环**：启动后携带 `TokenMatrixSetup/<semver>` User-Agent 查询官网 `/api/downloads`（官网不可达时回退 GitHub Release 清单）并在后台静默下载验签，支持一键重启原地替换（Windows 静默 NSIS `/S` + 降权自拉起，macOS 同目录原子交换 + 10 秒健康握手防回滚）及升级后配置/组件/钱包插件增量收敛；全程脱敏写入 `<appData>/logs/setup.log`，支持附带最多 5 张截图（二进制 `multipart/form-data`）通过 `POST /v1/feedback` 提交诊断反馈并返回 36 位回执单号。

## 继续使用安装前的会话

1. 展开安装详情，在对应客户端旁选择原来的供应商。Codex 使用 ChatGPT 订阅时选「ChatGPT 官方」或原来的官方卡片。使用其他中转站时选「安装前原配置」或原来的供应商卡片。
2. 退出并重开客户端，回到原项目。Codex CLI 可在原项目中运行 `codex resume` 查看已有会话。确认账号、模型和端点正确后再继续。
3. 登录已过期时，在原客户端重新登录。若自定义来源依赖单独的账号或端点，请先在该来源恢复配置。不要将会话文件或登录文件上传至反馈。

安装助手不迁移、重写或转发历史消息。不同账号、供应商或工作区能否看到同一条会话取决于原客户端。Claude Code、Antigravity 和 Grok Build 同样应先切回原配置并打开原工作区。

## 本地开发

1. 安装依赖并生成开发占位清单（无需下载大体积原生制品即可联调前后端）：

```sh
npm install
npm run bundle:stub
npm run tauri dev
```

2. 准备目标平台真实制品并打包：

```sh
# 默认极速瘦包（thin，导出预压缩组件并生成精简内嵌清单）
npm run bundle:prepare:thin -- --target windows-x64 --export-components ./thin-components
npm run tauri -- build --target x86_64-pc-windows-msvc --bundles nsis -- --locked

# 可选：单文件全量离线包（offline）
npm run bundle:prepare -- --mode offline --target windows-x64
npm run tauri -- build --target x86_64-pc-windows-msvc --bundles nsis -- --locked
```

3. 发版前锁步同步六处版本号：

```sh
node scripts/sync-version.mjs --version 0.6.0
```

## 构建与验证

```sh
npm run build
npm test
npm run test:ui
cargo check --locked --manifest-path src-tauri/Cargo.toml
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

- **日常 CI（`.github/workflows/ci.yml`）**：在 `windows-latest`、`macos-latest` 与 `ubuntu-24.04` 三平台执行 Node 单测（含真机案例契约、积木隔离单测与 PII 门禁）、前端构建、Playwright UI 回归及 Rust 编译与单测（含 Rust `serde` 与前端 `src/setup.ts` 双向接口契约校验）。
- **云端 VM 自动 E2E（`.github/workflows/cloud-e2e.yml`）**：在一次性 Windows + macOS + Linux VM 上构建真实瘦安装包，配合本地 0 元 Mock 网关跑完 `preset=cloud` 全套自动验收案例集（支持传入 `since_ref` 按 `watchPaths` 增量验收）。
- **打包与发布流水线（`.github/workflows/offline-bundle.yml`）**：构建 6 目标平台安装包（`windows-x64`、`windows-arm64`、`macos-arm64`、`macos-x64`、`linux-x64`、`linux-arm64`），执行代码签名、`e2e:verify` 制品完整性核验与 0 元 Mock `smoke` 回归门禁，并发上传 Release 产物并直推腾讯云 COS 后原子转正 GitHub Release，再通过 Webhook 通知官网同步。
