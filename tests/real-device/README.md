# 真机与云端 E2E 测试集快速上手

> 完整设计契约见 [docs/real-device-test-suite-spec.md](../../docs/real-device-test-suite-spec.md)。  
> 目标平台：**Windows（最高优先级）+ macOS + Linux（x64 / arm64）**。

## 1. 发版前 10 秒点将（只读，不修改本机）

```bash
# 按上个发版 tag 以来改动的文件自动筛出必测 Case（运行前确认当前 HEAD 已对齐 origin/main）
npm run test:plan -- --since <上个版本tag> --platform windows
npm run test:plan -- --since <上个版本tag> --platform macos
npm run test:plan -- --since <上个版本tag> --platform linux

# 按预设套餐筛选：cloud | device-only | smoke | installer | upgrade | ai-repair | full
npm run test:plan -- --preset cloud --platform windows
npm run test:plan -- --preset device-only --platform windows --out tests/real-device/reports/device-only.md

# 大版本需纳入精选真实 AI 救火用例（liveSelected <= 3）时显式追加 --include-ai-live
npm run test:plan -- --preset full --platform windows --include-ai-live
```

## 2. GitHub 云端 VM 0 元自动验收（推荐优先跑）

在 GitHub Actions 运行 **「云端 VM 自动 E2E 验收（Windows + macOS + Linux）」**（`.github/workflows/cloud-e2e.yml`）：

```bash
# 全量云端验收（覆盖全部 cloudAuto=true 案例）
gh workflow run cloud-e2e.yml --repo jasonmao-msj/matrix-setup --ref main \
  -f targets=all -f preset=cloud -f bundle_mode=thin -f include_ai_live=false

# 增量点将验收（按 since_ref..HEAD 命中 watchPaths 的用例 + 发版必跑项）
gh workflow run cloud-e2e.yml --repo jasonmao-msj/matrix-setup --ref main \
  -f targets=all -f preset=cloud -f since_ref=<上个版本tag> -f bundle_mode=thin -f include_ai_live=false
```

- 一次性 `windows-latest` + `macos-latest` + `ubuntu-24.04` VM 会自动构建真实瘦安装包、核验 6 大预压缩组件摘要与 CLI 启动、拉起本地 0 元 Mock 网关与下载源，全自动跑完所有 `cloudAuto: true` 案例（当前 Windows 34 条 / macOS 34 条 / Linux 33 条），并将验收报告与剩余 `device-only` 真机清单输出到 **Job Summary**。
- 云端全绿后，真机仅需按 `npm run test:plan -- --preset device-only` 过完系统安全弹窗、Deep Link、真实坏代理、非管理员/中文路径、全界面点击与线上网关 UA 兼容等物理不可替代项。

## 3. 在真机上执行用例

执行前必须显式开启主机写入安全锁（`TM_REAL_DEVICE_TEST=1` 或 `--allow-host-mutation`），所有 `autorun` 用例必须传入真实已安装主程序路径 `--executable`（或环境变量 `DESKTOP_EXECUTABLE`）。每个 Case 执行前自动创建快照，并在 `finally` 中强制还原。

```bash
# macOS 示例
TM_REAL_DEVICE_TEST=1 npm run test:real-device -- \
  --id B01-claude-legacy-litellm \
  --executable "/Applications/Token Matrix.app/Contents/MacOS/matrix-setup"

# Windows PowerShell 示例
$env:TM_REAL_DEVICE_TEST = "1"
npm run test:real-device -- \
  --preset device-only \
  --executable "$env:LOCALAPPDATA\Programs\Token Matrix\matrix-setup.exe"
```

验收报告自动写入 `tests/real-device/reports/`（已加入 `.gitignore`，不提交仓库）。

## 4. 从线上异常快速起草脱敏回归 Case

```bash
# 方式 A：从官网后台失败/AI 兜底安装报告起草（需具备 downloads.read 权限的 x-api-key）
TM_ADMIN_API_KEY="$TM_ADMIN_API_KEY" npm run test:draft-case -- --list-failed --range 30d --filter failed
TM_ADMIN_API_KEY="$TM_ADMIN_API_KEY" npm run test:draft-case -- --from-metrics <report-uuid> --slug claude-proxy-bug --write

# 方式 B：从本地导出的 metrics 或 /v1/feedback JSON 文件起草
npm run test:draft-case -- --from-metrics-file /path/to/metrics.json --slug codex-cfg-bug --write
npm run test:draft-case -- --from-feedback-file /path/to/feedback.json --slug win-path-bug --write
```

生成的草稿默认 `status: "draft"` 且已剥离用户 PII 与原始日志。补全积木断言并改为 `status: "active"` 后运行 `npm test`，1 秒内完成 Schema、积木参数、防假阳性契约、`watchPaths` 存在性及公开仓敏感信息扫描校验。
