# 测试规则

按改动影响范围选择最小充分验证集：

1. **前端与清单脚本修改**：
   - `npm run build`（含 `vue-tsc --noEmit` 类型检查与 Vite 生产打包）
   - `npm test`（Node 原生 TypeScript 单元测试）
2. **Rust 确定性安装器 / CC Switch 落盘 / Codex Doctor 修改**：
   - `cargo check --manifest-path src-tauri/Cargo.toml`
   - `cargo test --manifest-path src-tauri/Cargo.toml`
   - 所有文件写入、SQLite 种子落盘、环境变量拼装测试必须在 `tempfile::TempDir` 隔离目录中运行，严禁修改宿主机真实 `~/.claude`、`~/.codex`、`~/.gemini`、`~/.cc-switch` 或真实用户注册表。
3. **跨平台与 Windows 优先验收**：
   - 涉及 `#[cfg(windows)]` 分支（注册表 `Uninstall` 扫描、PE 文件版本读取、注册表 PATH、MSI 互斥锁、Toolhelp32 进程快照、运行中 `.exe` 重命名替换）的改动，需确保非 Windows 开发机（macOS）可正常 `cargo check` 且在 GitHub Actions `windows-latest` / `windows-2022` 上通过编译与测试。
   - 全量离线安装包验收使用 `npm run e2e:verify`（`scripts/e2e-verify-installer.mjs`）：常规构建执行 `--mode offline-bundle-check` 核验内嵌 5 大原生制品 SHA-256 与原生 CLI 启动；一次性托管运行机开启 `live` 时执行 `--mode live`，要求从拉起到三路并发探针就绪总耗时 `< 5 分钟` 且 `logs/setup.log` 无任何明文密钥。
4. **发版前真机测试集与用户反馈防回归（Windows + macOS）**：
  - 每次 `npm test` 自动执行 `tests/real-device-cases.test.ts`（案例 Schema、积木参数、仓库 `watchPaths` 存在性及公开仓 PII/密钥防泄露门禁）、`tests/real-device-blocks.test.ts`（临时目录隔离的跨平台积木与 0 元本地 Mock 网关单测）和 `tests/draft-case.test.ts`。
  - 发版前优先按需触发 GitHub Actions `.github/workflows/cloud-e2e.yml`（公开仓免费，Win+macOS 云端 VM 自动跑完 `preset=cloud` 0 元 Mock 案例集），再在真机完成 `npm run test:plan -- --preset device-only` 不可替代项（或按改动运行 `npm run test:plan -- --since <上个版本tag> --platform windows|macos`）。完整说明见 `tests/real-device/README.md` 与 `docs/real-device-test-suite-spec.md`。
  - 修复真实用户线上异常时，建议在同一个 PR 中通过 `npm run test:draft-case` 或模板新增对应 Case JSON 并随 `npm test` 一并合入。
