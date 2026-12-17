# GitHub Release 自动同步、后台版本切换与官网一键唤起对接规范

本文档定义 `matrix-setup`（桌面离线安装器仓库）、管理后台（平台「C 端运营」）与 C 端官网的三端自动化联动契约，实现：

1. **打包发版后零人工上传**：推送 `v*` 标签并在真机 E2E 验收全绿后，流水线原子发布正式 GitHub Release 并附带标准机器可读清单 `release-manifest.json`；后台自动同步新版本包信息（并可自动镜像至自有高速对象存储/CDN）。
2. **管理员与运维后台自由选版本**：支持 **「自动跟随最新正式版」**（发版即上线）与 **「锁定指定版本」**（一键灰度/秒级回滚）两种运维模式。
3. **官网智能下载与一键免粘贴激活**：官网展示当前后台生效版本的各系统安装包，并在发 Key 页提供 `tokenmatrix://connect?key=...` 一键唤起入口。

---

## 一、`matrix-setup` 发版产物契约（已在本仓库落地）

每次在 `jasonmao-msj/matrix-setup` 推送 `v*` 标签（如 `v0.1.0`）或在 Actions 手动勾选 `publish_release=true` 时，`.github/workflows/offline-bundle.yml` 的 `publish_release` 任务执行以下原子流程：

1. **无空格规范化命名**：将各平台安装包统一重命名为 `token-matrix-setup-<version>-<target>.<ext>`（如 `token-matrix-setup-0.1.0-windows-x64.exe`、`token-matrix-setup-0.1.0-macos-arm64.dmg`）。
2. **草稿上传 → 原子转正**：所有 600MB+ 大体积二进制、`release-manifest.json` 与 `SHA256SUMS.txt` 均先上传至草稿 Release，**全部上传完毕后才原子切换为正式 Release（`--draft=false`）**，杜绝后台轮询读到未传完的半成品版本。
3. **标准清单 `release-manifest.json` 结构**：

```json
{
  "schemaVersion": 1,
  "repo": "jasonmao-msj/matrix-setup",
  "tag": "v0.1.0",
  "version": "0.1.0",
  "prerelease": false,
  "publishedAt": "2026-12-12T07:00:00.000Z",
  "deepLink": {
    "scheme": "tokenmatrix",
    "connectTemplate": "tokenmatrix://connect?key={key}"
  },
  "bundledComponents": {
    "ccswitch": "4.0.51",
    "orca": "1.4.299",
    "codex": "0.177.3",
    "claude": "2.1.334",
    "agy": "1.5.23"
  },
  "packages": {
    "windows-x64": {
      "target": "windows-x64",
      "os": "windows",
      "arch": "x64",
      "format": "nsis",
      "label": "Windows (64-bit)",
      "fileName": "token-matrix-setup-0.1.0-windows-x64.exe",
      "size": 665845760,
      "sha256": "<64位hex>",
      "downloadUrl": "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.1.0/token-matrix-setup-0.1.0-windows-x64.exe"
    },
    "macos-arm64": {
      "target": "macos-arm64",
      "os": "macos",
      "arch": "arm64",
      "format": "dmg",
      "label": "macOS (Apple Silicon)",
      "fileName": "token-matrix-setup-0.1.0-macos-arm64.dmg",
      "size": 524288000,
      "sha256": "<64位hex>",
      "downloadUrl": "https://github.com/jasonmao-msj/matrix-setup/releases/download/v0.1.0/token-matrix-setup-0.1.0-macos-arm64.dmg"
    }
  }
}
```

---

## 二、管理后台自动发现机制（Webhook + 定时轮询双保险）

管理后台服务端无需任何人工上传，通过以下任一（或组合）通道自动入库新版本：

1. **零配置定时轮询（推荐必选兜底，每 5~10 分钟 + 后台手动「立即同步」按钮）**：
   - 请求 `GET https://api.github.com/repos/jasonmao-msj/matrix-setup/releases?per_page=20`（携带 `If-None-Match` ETag 不消耗配额）。
   - 过滤掉 `draft === true` 的条目；对每个 Release 查找名为 `release-manifest.json` 的 Asset，下载解析后按 `tag` 幂等 Upsert 到后台版本表。
2. **发版秒级 Webhook 推送（可选加速）**：
   - 在 `matrix-setup` 仓库配置 Secrets `RELEASE_WEBHOOK_URL` 与 `RELEASE_WEBHOOK_SECRET`；
   - Release 转正瞬间，GitHub Actions 自动向 `RELEASE_WEBHOOK_URL` 发送 `POST`（Body 即 `release-manifest.json` 原文，请求头带 `X-Matrix-Signature-256: sha256=<HMAC-SHA256>`）。
3. **可选国内高速镜像同步**：
   - 后台检测到某一版本成为生效版本后，后台 Worker 可自动按 `downloadUrl` 拉取安装包、核验 `sha256` 后转存至自有对象存储（R2 / OSS / S3）或 CDN 缓存目录，对外返回加速域名地址，全程无需人工搬运大文件。

---

## 三、管理员与运维后台版本控制模型（平台「C 端运营」）

在平台后台「C 端运营」增加 **「客户端安装包」** 管理卡片（复用现有管理员与 `consumer_ops` 的 `consumer.read` / `consumer.write` 权限）：

- **版本分发模式（`mode`）**：
  - `latest_stable`（默认）：自动选取已同步版本中 `prerelease = false` 的最新语义化版本；GitHub 一发正式版官网自动跟进。
  - `pinned`：管理员/运维从已同步的 GitHub Release 列表中下拉选定具体 `tag`（如紧急回滚至 `v0.1.0` 或定向灰度 `v0.2.0-rc.1`），保存即刻生效。
- **平台对 C 端官网接口（`GET /api/v1/consumer/installer`）**：
  - 返回当前生效版本的 `version`、`tag`、`published_at`、`deep_link`（`scheme` + `connect_template`）、`bundled_components` 及各平台 `packages` 下载信息。

---

## 四、C 端官网展示与一键唤起交互（`matrix`）

1. **首页 / 下载区**：
   - 服务端从平台 `/api/v1/consumer/installer` 获取当前生效版本（短缓存 60s），前端按访客系统自动推荐主下载按钮（**Windows 64 位优先**，macOS 区分 Apple Silicon / Intel），展开可下载全部平台包并展示 `SHA-256` 与内置 5 大组件版本。
2. **订单发 Key 成功页（`/orders/[orderNo]`）**：
   - 在展示 `order.key` 与「复制」按钮旁，并列提供主操作按钮 **「一键配置到本地工具」**，点击触发：
     ```text
     tokenmatrix://connect?key=<encodeURIComponent(order.key)>
     ```
   - 下方附轻量引导：「尚未安装桌面助手？点击下载对应系统离线安装包（约 1 分钟自动装齐并接通全部工具）」。

---

## 五、客户端应用内在线静默升级对接契约

客户端从 `v0.5.7` 起支持应用内后台静默下载（~4–5MB 瘦安装包）、完整性与数字签名校验，以及用户点击「立即重启升级」后的无向导原地替换重启（Windows 静默 NSIS `/S` + `hooks.nsh` 降权自拉起，macOS 同目录原子交换 + 10 秒 Health-Ack 崩溃自动回滚）。

1. **官网接口 `GET /api/downloads` 已有 `sha256` 字段契约（保持稳定）**：
   - 官网仓库 `matrix`（`shared/utils/downloads.ts` `ClientFile`）已对 `clients[].files[].sha256` 做 64 位十六进制强校验并在 `GET /api/downloads` 原样下发，客户端下载器直接消费该字段完成强制完整性校验：
     ```json
     {
       "os": "windows",
       "arch": "x64",
       "format": "exe",
       "url": "/api/downloads/file/matrix-setup/windows/x64",
       "fileName": "token-matrix-setup-0.5.7-windows-x64.exe",
       "size": 4561058,
       "sha256": "<64位hex>"
     }
     ```
   - 若服务端暂未透传 `sha256`，客户端会自动按**官网批准的精确版本号 `v{version}`** 补查同版本 GitHub Release 的 `release-manifest.json`（绝不查 `releases/latest`，保证后台 `pinned` 控版锁定不被绕过），下载后仍执行严格 SHA-256 与系统代码签名校验。
2. **后台控版与防降级策略**：
   - 客户端在线升级严格遵循**只升不降（`remote > current`）**；后台切换 `pinned` 锁定旧版时，会立即阻断未升级存量客户端继续升往新版本，已升级客户端如需回退，通过发布 `vX.Y.(Z+1)` 前向补丁版完成安全滚动修复。
3. **版本同步规范**：
   - 发版前统一运行 `node scripts/sync-version.mjs --version <X.Y.Z>`，原子同步五处锁步版本文件（`package.json`、`package-lock.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml` 与 `src-tauri/Cargo.lock`），确保 `CARGO_PKG_VERSION` 与发布 Tag 一致且 `cargo build --locked` 通过。
