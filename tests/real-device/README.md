# 真机测试集快速上手指南

> 完整设计规范见 `docs/real-device-test-suite-spec.md`（v1.1，基线 `v0.4.0`）。  
> 目标平台：**Windows（最高优先级）+ macOS**。

## 1. 发版前 10 秒点将（只读，不修改本机）

```bash
# 按上次发版 tag 以来改过哪些文件，自动挑出本次必测真机 Case
npm run test:plan -- --since v0.4.0 --platform windows
npm run test:plan -- --since v0.4.0 --platform macos

# 按预设套餐挑用例：cloud | device-only | smoke | installer | upgrade | ai-repair | full
npm run test:plan -- --preset cloud --platform windows
npm run test:plan -- --preset device-only --platform windows --out tests/real-device/reports/device-only.md

# 大版本需要跑精选 2 条真实 AI 救火用例时，显式追加 --include-ai-live（默认关闭防烧钱）
npm run test:plan -- --preset full --platform windows --include-ai-live
```

## 2. 在真机上执行用例（80% 机跑 + 20% 人工确认）

执行前必须显式打开主机写入安全锁（`TM_REAL_DEVICE_TEST=1` 或 `--allow-host-mutation`）。所有 Case 均在操作前自动创建快照备份，并在 `finally` 中强制还原。

```bash
# macOS 示例
TM_REAL_DEVICE_TEST=1 npm run test:real-device -- --id B01-claude-legacy-litellm

# Windows PowerShell 示例
$env:TM_REAL_DEVICE_TEST="1"
npm run test:real-device -- --since v0.4.0 --executable "$env:LOCALAPPDATA\Token Matrix\matrix-setup.exe"
```

验收报告自动输出到 `tests/real-device/reports/`（已加入 `.gitignore`，不提交仓库）。

## 2.5 GitHub 云端 VM 全自动跑 ~75% Case（公开仓免费 / 0 元 AI 费）

在 GitHub Actions 打开 **「云端 VM 自动 E2E 验收（Windows + macOS）」**（`.github/workflows/cloud-e2e.yml`），点击 **Run workflow**：
- 默认 `targets=both`、`preset=cloud`、`bundle_mode=thin`、`include_ai_live=false`；
- 云端一次性 `windows-latest` + `macos-latest` VM 自动构建真安装包、拉起 0 元本地 Mock 网关与本地预压缩组件源、跑完 16~17 条核心/脏电脑/Mock AI 场景，并将验收单与剩余 5 分钟真机手工清单直接输出到 **Job Summary**（同时上传 14 天过期 Markdown 报告 Artifact）。
- 云端跑绿后，本地只需按 `npm run test:plan -- --preset device-only` 过完剩余不可替代的真机体验项（国内网络/杀软弹窗/Deep Link/打开 Orca 发消息）即可发版。

## 3. 收到新用户反馈后，3 分钟沉淀为永久 Case

```bash
# 方式 A：从管理后台失败安装报告起草（需 downloads.read 权限的 x-api-key）
TM_ADMIN_API_KEY=<key> npm run test:draft-case -- --list-failed
TM_ADMIN_API_KEY=<key> npm run test:draft-case -- --from-metrics <report-uuid> --slug claude-proxy-bug --write

# 方式 B：从本地导出的 /v1/feedback JSON 文件起草
npm run test:draft-case -- --from-feedback-file /path/to/feedback.json --slug win-path-bug --write
```

生成的草稿默认 `status: "draft"`，已自动剥离 `userId` / `userEmail` / `keyFingerprint` 与原始日志。人工补充具体积木并改为 `status: "active"` 后运行：

```bash
npm test
```

`npm test` 会在 1 秒内完成 Schema 校验、积木参数校验、夹具与 `watchPaths` 存在性检查、公开仓 PII/密钥防泄露门禁及发版必跑/真实 AI 数量上限检查。
