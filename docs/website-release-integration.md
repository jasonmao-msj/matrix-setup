# 官网分发、后台控版、运行时接口与在线升级对接契约

本文档记录 `matrix-setup`（桌面安装助手公开仓）、`matrix`（C 端官网与管理后台）及 `token2api`（模型网关与平台）三端已落地的生产对接契约。

---

## 一、发版产物、COS 直推与 Webhook 同步契约

在 `jasonmao-msj/matrix-setup` 推送 `v*` 附注标签（如 `v0.5.9`）时，`.github/workflows/offline-bundle.yml` 自动以默认 **`thin` 瘦包模式** 构建四平台目标（`windows-x64`、`windows-arm64`、`macos-arm64`、`macos-x64`）：

1. **构建期验证**：对 Windows（Authenticode）与 macOS（Developer ID / ad-hoc）产物签名后，在原生运行机静默释放并依次通过 `scripts/e2e-verify-installer.mjs`（5 大预压缩组件 wire/raw 双重 SHA-256 与原生 CLI `--version` 启动校验）和 `tests/real-device/run-plan.mjs`（0 元 Mock 网关 `smoke` 端到端回归）。
2. **27 个标准化 Release 产物**：
   - 4 个无空格安装包：`token-matrix-setup-<ver>-<target>.<ext>`（`.exe` / `.dmg`）；
   - 20 个预压缩组件包：`component-<comp>-<compVer>-<target>.<ext>`；
   - 3 份校验清单：`release-manifest.json`（含 `bundleMode: "thin"`、`deepLink`、`bundledComponents`、`packages`）、`components-manifest.json` 与 `SHA256SUMS.txt`。
3. **草稿上传 → COS 直推 → 原子转正 → 最新页刷新等待 → Webhook 推送**：
   - 全部 27 个产物先上传至 **Draft Release**；
   - `scripts/sync-release-to-cos.mjs` 以 2 MiB 分片并发直推腾讯云 COS（`installers/matrix-setup/<ver>/...`），按文件大小幂等跳过已存在对象；
   - COS 全部就绪后才将 GitHub Release **原子转正（`--draft=false`）**，杜绝官网或客户端读到半成品；
   - 正式版转正后轮询确认 GitHub `/releases/latest` 已指向当前 Tag，再向 `RELEASE_WEBHOOK_URL`（官网 `POST /api/installer/release-webhook`）发送 `release-manifest.json` 原文并附 `X-Matrix-Signature-256: sha256=<HMAC-SHA256>`。
   - **Webhook 响应语义**：官网返回 **HTTP 202（`"triggered": true`）** 表示已携带 `expectedTag` 立即触发同步；返回 **HTTP 200（`"triggered": false`）** 表示按后台策略忽略（如后台当前锁定了指定历史 Tag、关闭了自动同步，或本次为 `-rc`/`-beta` 预发布版）。官网同时保留每 30 分钟定时轮询与后台 `/admin/downloads` 手动「立即同步」兜底。

---

## 二、官网与网关运行时接口契约

| 归属服务 | 接口 / 协议 | 用途与核心契约 |
| --- | --- | --- |
| 官网 `matrix` | `tokenmatrix://connect?key={key}` | 首页下载区、控制台订阅中心（`/console/center`）与订单页（`/orders/[orderNo]`）一键唤起单实例桌面助手并自动导入凭据 |
| 官网 `matrix` | `POST /api/auth/login` | 客户端邮箱密码 + 可选 TOTP 两步验证码直登，签发或读取该用户 C 端 API Key |
| 官网 `matrix` | `GET /api/downloads` | 客户端启动版本检查与网页下载唯一清单源（含当前后台生效 `version`、各系统文件 `url`、`size`、`sha256`、`note`） |
| 官网 `matrix` | `GET /api/downloads/components/:target` & `/component/:target/:componentId` | `thin` 瘦安装器拉取当前目标平台的预压缩组件清单与 COS/CDN 加速下载跳转 |
| 官网 `matrix` | `GET /api/installer/config` | 下发 6 档精选模型推荐表、网关动态客户端最低版本约束 `clientConstraints` 及后台可热更新的 `repairConfig`（`REPAIR_SKILL.md` 与常见故障预设） |
| 官网 `matrix` | `GET /api/installer/balance` | 实时校验当前 API Key 对应模型钱包余额是否满足最低安装门槛（¥10，返回 `balanceFen`、`balanceE4`、`minInstallFen`、`minInstallE4`、`eligible`、`stale`）；不可达或旧版官网时静默回退网关 `/v1/models` 校验 |
| 官网 `matrix` | `POST /api/plugin/oauth/exchange-installer` | 在安装或升级 Orca 后换发仅具 `wallet:read` 只读权限的 Orca 钱包插件凭据（`tmo_...`），由 `installer/orca_plugin.rs` 绑定 `keyFingerprint` 原子写入 `~/.token-matrix/orca-wallet-handoff.json`（Unix `0600`），供内嵌离线钱包插件首次启动转存 `orca.secrets` 后立即销毁 |
| 官网 `matrix` | `POST /api/installer/probe/{start,extend,finish}` | 懒开启一次性安装探针免扣窗口（30 分钟 TTL，自动排障期可续期至最长 60 分钟；首次达标新号走网关直免扣且零扣费不入账，`consumer_payg_usage_daily`/`consumer_payg_usage_hourly` 与零钱/平台红包及 Orca 钱包余额均零变动，仅独立探针审计表 `consumer_payg_probe_logs` 与 `installer_subsidies` 记录内部成本，终身预算上限 5 元 / 120 次 / 5 次开窗；老号或未达标号静默降级为单轻量模型探测；常驻手动「AI 修复」绝不开窗） |
| 官网 `matrix` | `POST /api/installer/reports` | 自动上报脱敏量化安装报告（≤ 256 KiB，含四关门禁结果、`modelProbes`、`aiTasks`、存量迁移摘要），供后台 `GET /api/admin/downloads/metrics` 聚合钻取 |
| 网关 `token2api` | `GET /v1/models` | 校验 API Key 有效性并按 `(family, tools)` 返回该 Key 实际授权可用的模型集合 |
| 网关 `token2api` | `POST /v1/feedback` | 用户主动提交诊断反馈：无图时走 `application/json`（≤ 256 KiB），附带截图时走二进制 `multipart/form-data`（`report` JSON + 最多 5 张 PNG/JPEG/WebP 原始图片，单张 ≤ 1 MiB、总图 ≤ 4 MiB），成功返回 `HTTP 201 {"id":"<36位UUID>"}` |

---

## 三、应用内在线静默升级与版本锁步规范（`v0.5.7+`）

1. **只升不降与后台控版锁定**：
   - 客户端启动后异步请求官网 `GET /api/downloads`，仅当远端正式版 SemVer 严格大于本地 `CARGO_PKG_VERSION`（`remote > current`，自动跳过预发布版）时才触发静默下载。
   - 若官网未直接透传 `sha256`，客户端严格按**官网批准的精确版本号 `v{version}`** 补查对应 GitHub Release 的 `release-manifest.json`（绝不请求 `releases/latest`），确保后台 `/admin/downloads` 切换至「锁定指定版本」时不会被绕过。
   - 已升级客户端不执行反向降级；如需紧急止损，先在官网后台锁定回上一稳定 Tag 阻断增量升级，再发布 `vX.Y.(Z+1)` 前向补丁版滚动修复。
2. **双重验签与原地无感替换**：
   - 下载完成后在私有暂存目录闭句柄校验 **SHA-256 + 平台代码签名**（Windows Authenticode / macOS `codesign` & TeamIdentifier），就绪后提示「立即重启升级」。
   - **Windows**：全量包先通过 NTFS 硬链接锚定本地组件缓存；写入升级交接文件后以 `/S /D=<instdir>` 拉起已验签 NSIS 安装包静默覆盖，安装末尾由 `src-tauri/nsis/hooks.nsh` 借 `explorer.exe` 安全降权拉起新版。
   - **macOS**：前置检查可写性与签名一致性（拦截只读卷、App Translocation 或 ad-hoc 签名以防击穿 Keychain）；满足原地条件时静默提取 `.app` 同目录原子交换并执行 10 秒启动健康握手（新版未签收自动回滚旧版），不满足时直接打开已校验的本地 `.dmg`。
3. **五处版本号锁步工具**：
   - 发版前统一执行 `node scripts/sync-version.mjs --version <X.Y.Z>`，原子同步 `package.json`、`package-lock.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml` 与 `src-tauri/Cargo.lock`，避免 `--locked` 构建失败或客户端更新检测死循环。
