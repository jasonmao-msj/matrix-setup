# Token Matrix Setup 架构说明

## 1. 目标与平台范围

- **端到端 SLA**：用户从启动安装助手到 Orca、CC Switch 及已授权 Agent 全部通过探针验收，总耗时 **< 5 分钟**（常规确定性路径 **40 ~ 90 秒**，不含弱网首次组件下载耗时）。
- **平台策略**：**Windows（`x64` / `arm64`）为第一保障平台**，**macOS（`arm64` / `x64`）** 与 **Linux（`x64` / `arm64` `.deb`）** 并行支持。

---

## 2. 模块分层

```text
构建与制品层 (scripts/)
  ├─ bundle-catalog.json          : 6 大官方原生制品版本、URL、SHA-256 与最低版本下限
  ├─ prepare-bundle.mjs           : 生成 thin（导出预压缩包 + 精简清单）或 offline（内嵌 payload/）资源
  ├─ update-catalog.mjs           : 巡检各组件上游最新版本并回写 bundle-catalog.json
  ├─ sync-version.mjs             : 锁步同步 package.json / tauri.conf.json / Cargo.toml / tm-media Cargo.toml / 两份 lock 文件的版本号
  ├─ windows-sign.mjs             : Tauri Windows signCommand（覆盖主程序、NSIS 插件、uninstall.exe 与安装包）
  ├─ e2e-verify-installer.mjs     : 安装包制品完整性核验（组件双重 SHA-256、原生 CLI 与内置 tm-media `--version` 启动）
  ├─ generate-release-manifest.mjs: 规范化产物命名并输出 release-manifest.json / components-manifest.json
  ├─ upload-release-assets.mjs    : 并发上传 Release 产物至草稿 Release
  └─ sync-release-to-cos.mjs      : 分片并发直推 COS/S3，供草稿 Release 原子转正前就绪国内镜像

桌面宿主、鉴权与在线升级层 (src-tauri/src/)
  ├─ lib.rs         : Tauri 命令入口、单实例锁、tokenmatrix:// Deep Link 导入、CI 无头 autorun 通道
  ├─ auth.rs        : 官网邮箱密码 + 2FA 登录、异常系统代理自动切直连回退
  ├─ credential.rs  : Windows Credential Manager / macOS Keychain 凭据存取
  ├─ models.rs      : GET /v1/models 校验与四端（Codex / Claude / Antigravity / Grok）动态模型/探针规划
  ├─ site_config.rs : 拉取 GET /api/installer/config（精选模型/版本下限/REPAIR_SKILL，含未来家族动态扩展桶）、GET /api/installer/balance 余额门槛校验、POST /api/plugin/oauth/exchange-installer 只读凭据换发、探针免扣窗生命周期与量化报告上报
  ├─ state.rs       : 本地安装状态持久化与升级后延迟收敛记录
  └─ update.rs      : 携带 TokenMatrixSetup/<semver> UA 查询 GET /api/downloads 版本、后台静默下载验签、Windows NSIS / macOS 原子交换原地升级与健康握手

制品下载与校验层 (src-tauri/src/bundle/)
  ├─ mod.rs         : 表驱动组件元数据描述符（COMPONENT_DESCRIPTORS）、解析 bundle-manifest.json，统一抽象 offline 内嵌制品与 thin 远端制品
  └─ downloader.rs  : 4 路并发 Range 分片下载、国内加速源 → 官网 → 上游多源回退、gzip/zstd/raw 压缩流与解压后二进制双重 SHA-256 校验、持久组件缓存

确定性安装内核 (src-tauri/src/installer/)
  ├─ mod.rs         : 安装编排状态机、并发预取、本机巡检、配置往返切换与恢复原配置
  ├─ preflight.rs   : 架构校验、官方标准 CLI 目录准备、v0.1~v0.4.2 私有目录无感迁移清理
  ├─ cli.rs         : Codex Standalone 完整包 / Claude 官方版本布局 / Agy & Grok 原生落盘（拒绝脚本包装器，支持 Win 热替换）
  ├─ desktop.rs     : Windows 注册表 DisplayVersion/UninstallString + PE + orca.exe --version 综合检测（排除微软 SDK 同名 Orca.exe）、MSI 1618 锁轮询与 NSIS 静默安装；macOS hdiutil 挂载 .dmg + ditto 提取 .app 去隔离与 ~/Applications 降级
  ├─ env.rs         : Windows HKCU\Environment\Path（严格保留 REG_EXPAND_SZ + WM_SETTINGCHANGE）与 Unix 登录 Shell PATH 置顶
  ├─ ccswitch.rs    : 零弹窗单事务写入 cc-switch.db + 四端 Live 配置（含 Grok Build `grokbuild`、`~/.grok/config.toml`、自定义目录覆写、PROXY_MANAGED 拦截与孤儿代理自愈）
  ├─ orca_plugin.rs : 内嵌离线 Orca 钱包插件释放至 ~/.token-matrix/orca-wallet-plugin/current、双实例去重升级、fail-closed 审批与绑定 keyFingerprint 的一次性只读交接
  ├─ tm_media.rs    : 内置 tm-media 二进制按 SHA-256 去重原子安装至 ~/.local/bin，并在 Grok / Codex / Claude / Agy 四端配置幂等注册 stdio MCP；恢复原配置时精准移除
  ├─ verify.rs      : 确定性四关验收（入口一致 → 制品完整 → 配置清洁 → 隔离沙箱多模型并发探针）
  ├─ proc_exec.rs   : 子进程执行原语：NSIS / MSI 静默安装（空管道 + 超时清扫进程树，Windows 基于 Job Object）与带超时的同步输出捕获
  └─ fs_ops.rs      : 跨平台原子写入（0600 / 保留原权限 / 0755 三种权限策略、只读文件留档）与 Windows 文件锁退避重试的 rename / 目录提交

本地统一媒体 MCP (src-tauri/crates/tm-media/，独立二进制，随安装包内置于 resources/bundle/tools/)
  ├─ main.rs        : 入口：serve（默认，stdio MCP）、--version、--self-check（脱敏凭据自检 JSON）
  ├─ mcp.rs         : JSON-RPC 处理；按服务端目录动态暴露工具与 instructions，支持服务端 `mcp` 字段热覆写
  ├─ catalog.rs     : 拉取 /api/media-pricing 媒体模型目录（失败回退 /v1/models 推断），内存 60s + 磁盘缓存 ~/.cache/token-matrix/tm-media-catalog.json
  ├─ media.rs       : 图片 / 视频 / 音频 / 3D 生成、异步任务轮询、结果原子落盘并返回可点击本地链接
  └─ credentials.rs : 依次从 TM_MEDIA_* 环境变量、四端 CLI 配置（兼容 CC Switch 自定义目录）与通用环境变量解析网关地址与 API Key

AI 排障与诊断反馈层 (src-tauri/src/doctor/, repair.rs, diagnostics.rs, feedback.rs)
  ├─ doctor/mod.rs  : Codex → Claude → Agy 顺位隔离沙箱调用、工具轨迹解析、交互式提问/插话/截图透传
  ├─ repair.rs      : 常驻「AI 修复」请求与图片附件（≤3 张、单张 ≤2 MiB）边界解码校验
  ├─ diagnostics.rs : 全链路密钥/Token 脱敏与 2 MiB 双文件滚动日志 (<appData>/logs/setup.log)
  └─ feedback.rs    : POST /v1/feedback 诊断上报（纯 JSON 或最多 5 张二进制 multipart/form-data 截图）
```

---

## 3. 关键工程机制

### 3.1 双形态分发：默认极速瘦包（`thin`）与全量离线包（`offline`）

- **`thin` 模式（默认发版形态）**：安装包仅内嵌 `bundle-manifest.json`（记录 6 大组件原始与预压缩 SHA-256、尺寸与上游回退地址），安装包体积约 5 ~ 10 MB。安装期 `bundle/downloader.rs` 优先请求官网/COS 国内加速源，超时或异常时自动剥离坏代理并回退上游（原生支持 `.gz` / `.zst` / raw 流式解压与双重 SHA-256 校验），校验通过后缓存至系统缓存目录（`$LOCALAPPDATA\token-matrix-setup\components` / `~/Library/Caches/token-matrix-setup/components`），重装或升级未变组件零重复下载。
- **`offline` 模式（受限内网可选）**：构建期将 6 大原生制品直接打入资源目录 `payload/`，安装期零网络二进制拉取。

### 3.2 官方标准 CLI 落盘布局与 Windows 专项加固

为保证用户离开安装助手后在任意终端、IDE 或第三方工具中升级和调用行为完全符合官方预期，统一采用各 CLI 官方原生目录布局（预检阶段自动清理 v0.1~v0.4.2 遗留的 `%LOCALAPPDATA%\TokenMatrix\bin` 与旧 `PATH` 项）：

1. **目录布局**：
   - **Codex CLI**：完整解包官方 `codex-package`（含 `codex`、`codex-code-mode-host`、`rg`、按需 `codex-exec-server`、Windows `codex-command-runner` / `codex-windows-sandbox-setup` 沙箱伴随组件与 `codex-package.json`）至 `~/.codex/packages/standalone/current`，可见入口落盘于 Windows `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe`、macOS `~/.local/bin/codex`。
   - **Claude Code**：落盘官方版本目录 `~/.local/share/claude/versions/<ver>`，并在 `~/.local/bin/claude(.exe)` 建立入口（内置探针最低硬下限 `CLAUDE_PROBE_MIN_VERSION = 2.1.0`，叠加网关动态 `clientConstraints` 与 `scripts/bundle-catalog.json` 下限）。
   - **Antigravity CLI**：落盘 `~/.local/bin/agy(.exe)`。
   - **Grok Build**：按 xAI 官方规范落盘 `~/.grok/bin/grok(.exe)`（macOS / Linux 同步建立 `~/.local/bin/grok -> ~/.grok/bin/grok` 符号链接），并将 `~/.grok/bin` 持久化写入用户 PATH。
   - 接入更多未来 CLI 平台的方法详见 [docs/adding-new-cli-platform.md](./docs/adding-new-cli-platform.md)。
2. **拒绝残缺与脚本包装复用**：本机巡检遇到 npm/PowerShell `.cmd`/`.ps1` 包装脚本、低于生效版本下限（`clientConstraints` / `bundle-catalog.json` / Claude `2.1.0` 硬下限）、或缺失 `codex-package.json` 的单文件残缺二进制时，一律判定 `NeedsInstall` 强制升级为官方原生完整包。
3. **运行中 `.exe` 免强杀热替换**：Windows 目标 `.exe` 被其他终端持有内核 `SEC_IMAGE` 锁导致写入冲突时，利用 NTFS 允许重命名活动映像文件的特性将其原子改名为 `<name>.old.<ts>.exe`（后续预检自动回收），再落盘新版可执行文件。
4. **注册表 `PATH` 类型与 MSI 锁保护**：更新 `HKCU\Environment\Path` 时原样保持 `REG_EXPAND_SZ`（防止 `%USERPROFILE%` 等宏失效）并广播 `WM_SETTINGCHANGE`；调用 `msiexec` 前探测 `Global\_MSIExecute` 互斥锁，避免与系统后台安装冲突报 `1618`。

### 3.3 CC Switch 双写同步与多供应商切换

1. **代理接管安全保护**：安装前检查 `~/.cc-switch/cc-switch.db`（`proxy_config`）与三端 Live 配置中的 `PROXY_MANAGED` 占位符。若 CC Switch 正在运行且开启了本地代理接管，明确提示或协调退出，绝不静默覆写破坏代理链路；若 CC Switch 未运行但残留孤儿占位符，则自动备份至 `.proxy-managed.bak`（不污染真实 `.orig` 原始备份）并复位直连。
2. **自定义目录覆写感知**：自动读取 `~/.cc-switch/settings.json` 中的 `claudeConfigDir` / `codexConfigDir` / `agyConfigDir` / `grokConfigDir`，保证落盘、探针与恢复路径和 CC Switch 完全一致。
3. **原子落盘与往返切换**：单事务 Upsert `cc-switch.db` 供应商记录（含 `app_type = 'grokbuild'`）并同步更新 `~/.cc-switch/settings.json` 当前供应商指针（`currentProviderClaude` / `currentProviderCodex` / `currentProviderAgy` / `currentProviderGrokbuild`）及四端 Live 配置（含 Claude `FABLE` / `OPUS` / `SONNET` / `HAIKU` 四档独立环境变量、Grok `[models].default` + `[model."<model>"]` 单表投影、清理废弃顶层键与未知 Schema 键）。安装后支持在 UI 内一键在 `Token Matrix` 与用户原配置间无损往返切换。

### 3.4 确定性四关验收与懒开启免扣探针窗

每个已授权 CLI 必须依次通过 `installer::verify` 四道独立门禁才可标记 `Ready`：
- **关 1（入口一致）**：在真实登录 Shell（macOS）或合并注册表 `PATH`（Windows）中解析命令，确认第一顺位命中目标可执行文件而非 npm/Homebrew 旧版遮蔽。
- **关 2（制品完整）**：独立进程执行 `--version`（显式禁用 Claude/Agy 后台自动更新器），核验二进制可启动、伴随文件齐全且版本满足下限。
- **关 3（配置清洁）**：校验 Live 配置文件语法有效、指向 Token Matrix 网关且无冲突旧键或残留环境变量。
- **关 4（隔离连通探针）**：构造临时隔离沙箱目录（仅复制本次核心网关配置，剥离用户第三方损坏 MCP/插件/旧 `auth.json`），并发探测已授权模型（注入唯一权威 `X-TM-Install-Probe` 免扣会话头，Codex 隔离探针/自愈沙箱在探针期额外设置 `supports_websockets = false` 作为纵深兜底而不修改用户真实配置）。免扣窗口延迟至首次实际模型调用前才向 `POST /api/installer/probe/start` 开启并支持自动续期，网关对命中探针直接零扣费豁免并隔离写入独立 `consumer_payg_probe_logs`（不入 C 端 `consumer_payg_usage_daily`/`hourly` 流水，模型钱包与 Orca 钱包零变动），无免扣资格账号自动静默降级为每端单轻量主力模型探测。

### 3.5 零信任多 CLI AI 自愈与在线静默升级

- **多引擎顺位与零信任复验**：自动自愈与常驻「AI 修复」共享 `doctor` 沙箱执行器，按健康已装 CLI 顺位（`Codex CLI → Claude Code → Antigravity CLI`，优先避开故障组件自身）在一次性隔离目录中运行，多模态截图参数与提示词之间严格以 `--` 分隔；常驻手动修复绝不开启免费探针窗口。任何一轮 AI 返回后必须重新通过上述确定性验证器复验，模型口头声称成功但复验不过一律判败。
- **应用内在线静默升级与升级后收敛**：`update.rs` 携带 `User-Agent: TokenMatrixSetup/<semver>` 请求官网 `GET /api/downloads`（官网对此 UA 免登录放行并仅返回 `matrix-setup` 条目，同时放行 `/api/downloads/file/matrix-setup/:os/:arch` 下载跳转；官网不可达时回退 GitHub Release 清单），严格只升不降并遵循后台 `pinned` 控版锁定，后台下载并校验 SHA-256 与系统代码签名后进入 `readyToRestart`。用户确认重启后，Windows 通过静默 NSIS `/S` + `nsis/hooks.nsh` 借 `explorer.exe` 降权自拉起，macOS 在可写且签名合规时执行同目录原子交换与 10 秒启动健康签收（崩溃自动回退旧版）。新版启动后由 `installer::mod::reconcile_after_upgrade_inner` 对仍处于 `Token Matrix` 模式的受管 CLI 执行非破坏性配置增量同步、按需补齐不达标组件，并核验/补装 Orca 钱包插件。

### 3.6 内嵌 Orca 钱包插件离线安装与零登录只读交接

- **离线内嵌与稳定目录**：二进制直接内嵌 `token-matrix-orca-wallet` 精简运行文件（位于 `src-tauri/resources/orca-wallet-plugin/`，与 `EMBEDDED_WALLET_PLUGIN_VERSION`、`orca-plugin.json`、`src/worker.ts` 三方锁步校验），安装/升级 Orca 时幂等释放至稳定目录 `~/.token-matrix/orca-wallet-plugin/current` 并自动清理历史 `v1.0.0`/`v1.1.0` 目录，零 GitHub 外网依赖。
- **双实例去重与 fail-closed 审批**：通过 `orca plugin list --json` 识别全部钱包实例；若存在旧版或共存 `jasonmao-msj.wallet`，先行卸载去重避免双钱包并存；对已装 `local.wallet` 优先原地 `update`（源目录变更或失败时确保写入交接凭据并卸载重装），任何 `exit=3` 审批挑战均严格校验 `execution == "trusted-worker"`、4 项只读能力白名单与合法 `pluginKey`。
- **指纹绑定与跨账号零残留交接**：通过 `POST /api/plugin/oauth/exchange-installer` 换发仅具 `wallet:read` 权限的 `tmo_...` 只读凭据，绑定当前 API Key 非敏感 `keyFingerprint` 原子写入 `~/.token-matrix/orca-wallet-handoff.json`（Unix `0600`）；`disconnect_key` / 登录 / 切换账号时立即清理磁盘交接文件，插件启动时无论是否已登录均检查并销毁该文件（切号时清空旧账号缓存并覆写钥匙串）。
- **Orca 宿主延迟就绪监听与升级收敛补装**：若安装结束或升级收敛（`reconcile_after_upgrade_inner` 阶段 2B）时 Orca 桌面宿主尚未运行（`HostNotReady`），安装器会先落盘只读交接凭据并拉起单飞后台监听器（`arm_orca_wallet_plugin_watcher`，最多守候 5 分钟等待 Orca 进程启动，用户点击「打开 Orca」时亦主动激活；检测到进程后预热 2 秒并最多重试 12 次），在 Orca 宿主就绪后自动完成插件离线安装与审批。

### 3.7 本地统一媒体 MCP（`tm-media`）

- **自动注册**：安装与升级收敛时，`installer/tm_media.rs` 将内置 `tm-media` 安装至 `~/.local/bin`，并为已授权 CLI 写入名为 `tm-media` 的 stdio MCP 条目：Grok Build 与 Codex CLI 写各自 `config.toml`，Claude Code 写 `~/.claude.json`，Antigravity CLI 写 `mcp_config.json`（目录均遵循 CC Switch 自定义目录覆写）。保留用户已有 MCP 与其他配置，文件损坏时告警跳过；失败不阻断主流程。
- **凭据**：运行时从 CLI 配置读取 Token Matrix 网关地址与 API Key，无需单独配置。
- **动态工具暴露**：`initialize` 与 `tools/list` 按服务端媒体目录（`/api/media-pricing`）中已启用的模态决定暴露哪些工具：`list_media_models` 常驻，`generate_image` / `generate_video` / `generate_audio` / `generate_3d` / `get_media_task` / `invoke_media_model` 按需出现；目录不可用时回退为图片 + 视频。`edit_image`、`get_video_task` 不在列表中但仍可调用。
- **服务端热覆写**：目录的 `mcp` 字段可覆写 server instructions（≤ 2048 字符）、单个工具描述（≤ 1024 字符）并通过 `enabled` 开关任意工具，未知工具名被忽略。
- **目录缓存**：发现阶段依次使用内存缓存（60 秒）→ 新鲜磁盘缓存（5 分钟，`~/.cache/token-matrix/tm-media-catalog.json`，按站点与网关地址隔离）→ 1.5 秒在线拉取 → 过期磁盘缓存。
- **上下文预算**：`mcp.rs` 单测约束默认（图片 + 视频）工具 Schema 与 instructions 合计 < 5500 字符，并校验全部 Schema 为严格 Draft-7。
- **结果展示**：生成结果原子落盘后返回 `absolute_path`、`file_url`、`markdown` 与 `display_hint`；图片给出内联嵌入，视频 / 音频给出可点击本地链接，便于在 Orca 内置播放器中直接打开。

