# 测试规则

按改动影响范围选择最小充分验证集：

1. **前端、UI 与清单脚本修改**：
   - `npm run build`（含 `vue-tsc --noEmit` 类型检查与 Vite 生产打包）
   - `npm test`（Node 原生 TypeScript 单元测试）
   - 涉及界面交互或状态展示时运行 `npm run test:ui`（Playwright UI 回归，CI 在 `windows-latest` 与 `macos-latest` 双平台强制执行）
   - 修改前后端共享快照/修复/升级数据结构（`src/setup.ts`）时，必须同步运行 `cargo test --manifest-path src-tauri/Cargo.toml` 通过 `frontend_typescript_contract_matches_rust_serialized_snapshot` 双向字段契约校验
2. **Rust 确定性安装器 / 在线升级 / CC Switch 落盘 / AI Doctor 修改**：
   - `cargo check --locked --manifest-path src-tauri/Cargo.toml`
   - `cargo test --locked --manifest-path src-tauri/Cargo.toml`
   - 所有文件写入、SQLite 种子落盘、环境变量拼装测试必须在 `tempfile::TempDir` 隔离目录中运行，严禁修改宿主机真实 `~/.claude`、`~/.codex`、`~/.gemini`、`~/.cc-switch`、`~/.local/bin` 或真实用户注册表。
3. **跨平台与安装包构建验收（Windows 最高优先级 + macOS）**：
   - 涉及 `#[cfg(windows)]` 分支（注册表 `Uninstall` 扫描、PE 文件版本读取、注册表 `REG_EXPAND_SZ` PATH、MSI 互斥锁、Toolhelp32 进程快照、运行中 `.exe` 重命名替换、NSIS 静默升级钩子）的改动，需确保 macOS 开发机可正常 `cargo check` 且在 GitHub Actions `windows-latest` 与 `macos-latest` 双平台通过编译与测试。
   - 安装包与制品核验使用 `npm run e2e:verify`（`scripts/e2e-verify-installer.mjs`）：`--mode offline-bundle-check` 同时支持默认 `thin` 模式（结合 `--components-dir` / `TM_THIN_COMPONENTS_DIR` 核验 5 大预压缩组件 wire/raw 双重 SHA-256、解包完整性与原生 CLI `--version` 启动）和 `offline` 模式（核验内嵌 `payload/` 制品摘要与 CLI 启动）；发版流水线同时执行 0 元 Mock 网关 `smoke` 回归门禁；显式开启 `live` 时执行 `--mode live`，核验真实 Key `< 5 分钟` 全链路就绪且 `logs/setup.log` 零密钥泄露。
4. **发版前真机测试集与用户反馈防回归（Windows + macOS）**：
  - 每次 `npm test` 自动执行 `tests/real-device-cases.test.ts`（案例 Schema、积木参数、仓库 `watchPaths` 存在性及公开仓 PII/密钥防泄露门禁）、`tests/real-device-blocks.test.ts`（临时目录隔离的跨平台积木与 0 元本地 Mock 网关单测）和 `tests/draft-case.test.ts`。
  - 发版前优先按需触发 GitHub Actions `.github/workflows/cloud-e2e.yml`（公开仓免费，Win+macOS 云端 VM 自动跑完 `preset=cloud` 0 元 Mock 案例集），再在真机完成 `npm run test:plan -- --preset device-only` 不可替代项（或按改动运行 `npm run test:plan -- --since <上个版本tag> --platform windows|macos`）。完整说明见 `tests/real-device/README.md` 与 `docs/real-device-test-suite-spec.md`。
  - 修复真实用户线上异常时，建议在同一个 PR 中通过 `npm run test:draft-case` 或模板新增对应 Case JSON 并随 `npm test` 一并合入。
