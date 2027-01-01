# 官网分发、后台控版、运行时接口与在线升级对接契约

本文档记录 `matrix-setup`（桌面安装助手公开仓）、`matrix`（C 端官网与管理后台）及 `token2api`（模型网关与平台）三端已落地的生产对接契约。

---

## 一、发版产物、COS 直推与 Webhook 同步契约

在 `jasonmao-msj/matrix-setup` 推送 `v*` 附注标签（如 `v0.6.3`）时，`.github/workflows/offline-bundle.yml` 自动以默认 **`thin` 瘦包模式** 构建 6 目标平台（`windows-x64`、`windows-arm64`、`macos-arm64`、`macos-x64`、`linux-x64`、`linux-arm64`）：

1. **构建期验证**：先构建 `tm-media` 并内置至 `src-tauri/resources/bundle/tools/`（Windows 同步签名），再对 Windows（Authenticode）与 macOS（Developer ID / ad-hoc）产物签名并在 Windows / macOS / Linux 原生运行机释放安装后，依次通过 `scripts/e2e-verify-installer.mjs`（6 大预压缩组件 wire/raw 双重 SHA-256、原生 CLI 与内置 `tm-media` 的 `--version` 启动校验）和 `tests/real-device/run-plan.mjs`（0 元 Mock 网关 `smoke` 端到端回归）。
2. **45 个标准化 Release 产物**：
   - 6 个无空格安装包：`token-matrix-setup-<ver>-<target>.<ext>`（`.exe` / `.dmg` / `.deb`）；
   - 36 个预压缩组件包：`component-<comp>-<compVer>-<target>-<filename>[.gz]`（原始单二进制如 `claude`/`agy` 加 `.gz`，上游 `.gz` 二进制如 `grok` 原样复用，已压缩包 `.tar.gz`/`.dmg`/`.msi`/`.exe`/`.AppImage` 原样直传）；
   - 3 份校验清单：`release-manifest.json`（含 `bundleMode: "thin"`、`deepLink`、`bundledComponents`、`packages`）、`components-manifest.json` 与 `SHA256SUMS.txt`。
3. **草稿并发上传 → COS 直推 → 原子转正 → 最新页刷新等待 → Webhook 推送**：
   - 全部 45 个产物先由 `scripts/upload-release-assets.mjs` 并发上传至 **Draft Release**；
   - `scripts/sync-release-to-cos.mjs` 以 2 MiB 分片并发直推腾讯云 COS，安装包落盘 `installers/matrix-setup/<ver>/matrix-setup-<ver>-<os>-<arch>.<ext>`，预压缩组件落盘 `installers/components/<compId>/<compVer>/<target>/<assetName>`，按文件大小 `HEAD` 幂等跳过已存在对象；
   - COS 全部就绪后才将 GitHub Release **原子转正（`--draft=false`）**，杜绝官网或客户端读到半成品；
   - 正式版转正后轮询确认 GitHub `/releases/latest` 已指向当前 Tag，再向 `RELEASE_WEBHOOK_URL`（官网 `POST /api/installer/release-webhook`）发送 `release-manifest.json` 原文并附 `X-Matrix-Signature-256: sha256=<HMAC-SHA256>`。
   - **Webhook 响应语义**：官网返回 **HTTP 202（`"triggered": true`）** 表示已携带 `expectedTag` 立即触发同步；返回 **HTTP 200（`"triggered": false`）** 表示按后台策略忽略（如后台当前锁定了指定历史 Tag、关闭了自动同步，或本次为 `-rc`/`-beta` 预发布版）。官网同时保留每 30 分钟定时轮询与后台 `/admin/downloads` 手动「立即同步」兜底。

---

## 二、官网与网关运行时接口契约

| 归属服务 | 接口 / 协议 | 用途与核心契约 |
| --- | --- | --- |
| 官网 `matrix` | `tokenmatrix://connect?key={key}` | 顶部导航「下载客户端」弹窗、控制台工作台（`/console/center`）及客户端下载组件一键唤起单实例桌面助手并自动导入凭据 |
| 官网 `matrix` | `POST /api/auth/login`（接 `GET /api/console/home`、`POST /api/console/key/reveal`、`POST /api/auth/logout`） | 客户端邮箱密码 + 可选 TOTP 两步验证码建立临时网页会话，拉取用户专属 C 端 API Key 后立即注销会话（本地绝不保存密码或网页 Cookie） |
| 官网 `matrix` | `GET /api/downloads` | 客户端版本检查与网页下载唯一清单源（`Cache-Control: no-store`）。网页请求须登录态（`requireUser`，返回全部客户端）；桌面安装器自更新客户端无登录态 Cookie，携带 `User-Agent: TokenMatrixSetup/<semver>`（匹配 `^TokenMatrixSetup/\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.-]{1,48})?$`）按 IP 限流（60 次 / 10 分钟）免 Cookie 放行，且**仅返回 `id: "matrix-setup"` 条目**（含当前后台生效 `version`、各系统文件 `url`、`size`、`sha256`、`note`） |
| 官网 `matrix` | `GET /api/downloads/file/:clientId/:os/:arch` | 动态安装包下载跳转（`Cache-Control: no-store`，IP 限流 30 次 / 10 分钟，`302` 跳转至 10 分钟短时效 SigV4 预签名 COS/S3 链接）。默认须网页登录态（`requireUser`）；仅当 `clientId === "matrix-setup"` 且携带合法 `User-Agent: TokenMatrixSetup/<semver>` 时免 Cookie 放行给应用内静默更新下载 |
| 官网 `matrix` | `GET /api/downloads/components/:target` & `GET /api/downloads/component/:target/:componentId` | `thin` 瘦安装器按需拉取目标平台预压缩组件清单与镜像下载（均免登录、IP 限流 60 次 / 10 分钟）：清单接口 `Cache-Control: public, max-age=60`，返回按优先级排序的多源 `urls`（动态 COS 预签名 → 可选备用 CDN → 官方上游）；单组件下载接口 `Cache-Control: no-store`，`302` 跳转至 10 分钟短时效 SigV4 预签名链接 |
| 官网 `matrix` | `GET /api/installer/config` | 公开只读配置（`Cache-Control: public, max-age=60`），下发 6 档精选模型推荐表 `probeModels`、网关动态客户端最低版本约束 `clientConstraints` 及后台可热更新的 `repair`（`REPAIR_SKILL.md` 与常见故障预设） |
| 官网 `matrix` ↔ 网关 `token2api` | `PUT /api/v1/consumer/client-models` → 网关原生三端模型发现 | 官网管理后台「模型清单」为唯一上游数据源，保存时将三端展示模型列表 `client_models`（`codex` / `claude_code` / `antigravity_cli`）与友好展示名映射 `client_model_names` 同步至网关 `token2api`；网关在 `WithConsumer` 中按官方客户端 UA 过滤并按运营顺序重写三端原生模型列表响应（Codex `GET /v1/models?client_version=...` 重写 `priority` 与 `display_name` 并重算 ETag；Claude Code `GET /v1/models?limit=1000` 过滤并注入友好 `display_name`；Antigravity `GET /v1beta/models` 自动展开活跃思考档位变体 `-high/-medium/-low/-xhigh` 并注入 `displayName` 以解锁 Orca 思考强度滑块），普通 `GET /v1/models` 与全部推理 `POST` 不受影响；客户端在安装与升级收敛期探活网关 Codex 与 Claude 精简主推门控，未同步前自动安全降级不倒灌历史模型，同步后自动切换至网关原生动态发现。 |
| 官网 `matrix` | `GET /api/installer/balance` | `Authorization: Bearer <apiKey>` 鉴权（`Cache-Control: no-store`，按用户限流 60 次 / 分钟），实时校验当前 API Key 对应模型钱包余额是否满足最低安装门槛（¥10，返回 `balanceFen`、`balanceE4`、`minInstallFen`、`minInstallE4`、`eligible`、`stale`）；不可达或旧版官网时静默回退网关 `/v1/models` 校验 |
| 官网 `matrix` | `POST /api/plugin/oauth/exchange-installer` | `Authorization: Bearer <apiKey>` 鉴权（`Cache-Control: no-store`，按用户限流 15 次 / 分钟），提交 `{ clientId, deviceLabel }` 换发仅具 `wallet:read` 只读权限的 Orca 钱包插件凭据（`{ accessToken: "tmo_...", tokenType: "Bearer", scope: "wallet:read", expiresAt }`），由 `installer/orca_plugin.rs` 绑定 `keyFingerprint` 原子写入 `~/.token-matrix/orca-wallet-handoff.json`（Unix `0600`），供内嵌离线钱包插件首次启动转存 `orca.secrets` 后立即销毁 |
| 官网 `matrix` | `POST /api/installer/probe/{start,extend,finish}` | `Authorization: Bearer <apiKey>` 鉴权，懒开启一次性安装探针免扣窗口（`start` 传 `{ models }`，`extend`/`finish` 传 `{ sessionId }`；30 分钟 TTL，自动排障期可续期至最长 60 分钟；首次达标新号走网关直免扣且零扣费不入账，`consumer_payg_usage_daily`/`consumer_payg_usage_hourly` 与零钱/平台红包及 Orca 钱包余额均零变动，仅独立探针审计表 `consumer_payg_probe_logs` 与 `installer_subsidies` 记录内部成本，终身预算上限 5 元 / 120 次 / 5 次开窗；老号或未达标号静默降级为单轻量模型探测；常驻手动「AI 修复」绝不开窗） |
| 官网 `matrix` | `POST /api/installer/reports` | `Authorization: Bearer <apiKey>` 鉴权，自动上报脱敏安装报告（≤ 256 KiB，含组件状态、`walletPlugin` 钱包插件状态/版本/来源/免登录交接结果、`modelProbes`、`aiTasks`、存量迁移摘要，成功返回 `HTTP 201`），供后台 `GET /api/admin/downloads/metrics` 聚合展示 |
| 官网 `matrix` | `POST /api/installer/reports/plugin-status` | `Authorization: Bearer <apiKey>` 鉴权，按原装机 `reportKey` 回传 Orca 钱包插件延迟激活结果（`{ reportKey, appVersion, walletPlugin: { status, version, source, handoffWritten, deferred: true, reasonCode, elapsedMs } }`），用于补全装机时尚未打开 Orca、后续点击「打开 Orca」或重启安装器补装成功后的真实插件覆盖率（旧服务端返回 404 时客户端静默忽略） |
| 网关 `token2api` | `GET /v1/models` | `Authorization: Bearer <apiKey>` 校验 API Key 有效性并按 `(family, tools)` 返回该 Key 实际授权可用的模型集合 |
| 网关 `token2api` | `POST /v1/feedback` | 用户主动提交诊断反馈：无图时走 `application/json`（≤ 256 KiB），附带截图时走二进制 `multipart/form-data`（`report` JSON + 最多 5 张 PNG/JPEG/WebP 原始图片，单张 ≤ 1 MiB、总图 ≤ 4 MiB），成功返回 `HTTP 201 {"id":"<36位UUID>"}` |

---

## 三、应用内在线静默升级与版本锁步规范

1. **只升不降与后台控版锁定**：
   - 客户端启动后携带 `User-Agent: TokenMatrixSetup/<CARGO_PKG_VERSION>` 异步请求官网 `GET /api/downloads`（国内异常代理自动切直连重试，仅官网不可达时回退 GitHub Release 清单），仅当远端正式版 SemVer 严格大于本地 `CARGO_PKG_VERSION`（`remote > current`，自动跳过预发布版）时才触发静默下载（同样携带 `TokenMatrixSetup/<semver>` UA 请求 `/api/downloads/file/matrix-setup/:os/:arch`）。
   - 若官网未直接透传 `sha256`，客户端严格按**官网批准的精确版本号 `v{version}`** 补查对应 GitHub Release 的 `release-manifest.json`（绝不请求 `releases/latest`），确保后台 `/admin/downloads` 切换至「锁定指定版本」时不会被绕过。
   - 已升级客户端不执行反向降级；如需紧急止损，先在官网后台锁定回上一稳定 Tag 阻断增量升级，再发布 `vX.Y.(Z+1)` 前向补丁版滚动修复。
2. **双重验签、原地无感替换与升级后收敛**：
   - 下载完成后在私有暂存目录闭句柄校验 **SHA-256 + 平台代码签名**（Windows Authenticode / macOS `codesign` & TeamIdentifier），就绪后提示「立即重启升级」。
   - **Windows**：全量包先通过 NTFS 硬链接锚定本地组件缓存；写入升级交接文件后以 `/S /D=<instdir>` 拉起已验签 NSIS 安装包静默覆盖，安装末尾由 `src-tauri/nsis/hooks.nsh` 借 `explorer.exe` 安全降权拉起新版。
   - **macOS**：前置检查可写性与签名一致性（拦截只读卷、App Translocation 或 ad-hoc 签名以防击穿 Keychain）；满足原地条件时静默提取 `.app` 同目录原子交换并执行 10 秒启动健康握手（新版未签收自动回滚旧版），不满足时直接打开已校验的本地 `.dmg`。
   - **升级后收敛**：新版启动后通过 `reconcile_after_upgrade_inner` 自动对仍处于 `Token Matrix` 模式的受管 CLI 执行配置增量同步、按需单组件补齐，以及内嵌 Orca 钱包插件核验与宿主就绪监听。

3. **六处版本号锁步工具**：
   - 发版前统一执行 `node scripts/sync-version.mjs --version <X.Y.Z>`，原子同步 `package.json`、`package-lock.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`src-tauri/crates/tm-media/Cargo.toml` 与 `src-tauri/Cargo.lock`，避免 `--locked` 构建失败或客户端更新检测死循环。
