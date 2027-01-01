# 项目协作约定

- 使用中文沟通和编写项目文档；代码标识符使用英文。
- 技术栈固定为 Tauri 2、Vue 3、TypeScript、Vite，使用 npm 管理依赖。
- 项目定位为 Token Matrix 桌面安装助手，当前保障目标平台为 **Windows（最高优先级）**、**macOS** 与 **Linux（`x64` / `arm64` `.deb`）**。
- 核心架构原则：
  1. **默认极速瘦包（`thin`）+ 可选全量离线包（`offline`）**：面向 6 大官方原生制品（`CC Switch`、强制必装 `Orca`、`Codex CLI`、`Claude Code`、`Antigravity CLI`、`Grok Build`），默认以约 10MB 瘦安装器按需拉取预压缩组件并做双重 SHA-256 校验与本地缓存，同时保留全量离线单文件打包模式。
  2. **确定性引擎优先**：常规安装、环境变量与 PATH 注入、CC Switch 供应商静默落盘（SQLite `cc-switch.db` + Live 配置同步 + 自定义目录覆写）、内嵌 Orca 钱包插件离线去重安装与绑定 `keyFingerprint` 的只读凭据交接（`orca_plugin.rs`），以及 6 档多模型并发探针验证（含首次网关直免扣探针窗口与 `consumer_payg_probe_logs` 审计隔离，余额与 C 端用量零变动），全部由 Rust 确定性状态机完成，全程无需用户点击导入确认弹窗。
  3. **统一本地媒体 MCP（`tm-media`）**：安装与升级收敛时由 `installer/tm_media.rs` 将内置 `tm-media` 安装至 `~/.local/bin`，并幂等注册到已授权的 Codex（`config.toml`）、Claude Code（`~/.claude.json`）、Antigravity（`mcp_config.json`）与 Grok Build（`config.toml`），保留用户已有 MCP，失败不阻断主流程。
  4. **多 CLI 顺位 AI 兜底与常驻「AI 修复」**：仅在确定性引擎遭遇环境异常或用户主动发起常驻「AI 修复」时，按 `Codex → Claude Code → Antigravity` 顺位在隔离沙箱中结合服务端 SKILL 靶向排障（最多 3 轮），结束后必须由确定性验证器独立复验，绝不采信模型口头成功。
- 优先使用 Tauri 官方 API 和插件；系统权限按实际功能最小化配置。
- 前端修改运行 `npm run build`；Rust 修改运行 `cargo check --manifest-path src-tauri/Cargo.toml`。
- 按改动的影响范围选择测试，具体遵循 [测试规则](./TESTING.md)。
- 发版上线、多会话协调一起发、回退止损遵循 [发版协议](./.claude/skills/release/SKILL.md)（先拿 `.claude/skills/release/lease.sh` 租约，同一时间只允许一个会话发版）。
- 更新依赖时维护 `package-lock.json` 和 `src-tauri/Cargo.lock`，禁止提交 `node_modules`、`dist`、`target`、离线大体积 `payload`、`tests/real-device/reports/` 或密钥。
- **内嵌 Orca 钱包插件轮询抗压与同步红线（`src-tauri/resources/orca-wallet-plugin/` 与 `src-tauri/src/installer/orca_plugin.rs`）**：仅保留运行文件与独立仓 `token-matrix-orca-wallet` 逐字节同步，并保持 `EMBEDDED_WALLET_PLUGIN_VERSION`、`orca-plugin.json` 与 `src/worker.ts` 三方锁步；离线释放固定落盘 `~/.token-matrix/orca-wallet-plugin/current` 并去重卸载旧版/共存 `jasonmao-msj.wallet`，退登/切号必须清理 `~/.token-matrix/orca-wallet-handoff.json` 且绑定 `keyFingerprint`。任何改动严禁破坏抗压四件套——（1）冷启动零 `/overview` + 1.5s–15s 启动抖动 + `±15%` 轮询抖动；（2）HTTP `429` 严格遵守 `Retry-After`（5s–1800s 夹紧 + 正向抖动）及 `5xx`/网络超时指数退避（上限 1800s，200/304 立即清零，且 `/summary` 与 `/overview` 退避同步更新 `nextAllowedOverviewAtMs`）；（3）侧栏收起连续 `304` 降频（300s → 600s → 900s 上限，打开/刷新/余额变动立即恢复）与系统休眠唤醒漂移保护（超 60s 延迟 3s–30s 错峰）；（4）`summaryEtag`/`overviewEtag` 持久化跨重启命中 `304` + 跨端点余额变更 ABA ETag 失效 + 手动刷新按作用域 5s 防抖 + 状态栏转圈 IPC 降频至 200ms。

## 真机测试集与用户反馈防回归（必守规范）

完整机制见 [真机测试集 Spec](./docs/real-device-test-suite-spec.md) 与 [快速上手指南](./tests/real-device/README.md)：

- **修复真实用户线上异常必须沉淀 Case**：每次修复来自用户反馈、`/api/admin/downloads/metrics` 或 `/v1/feedback` 的真实线上问题时，应在**同一个 PR** 中新增或加强 `tests/real-device/cases/` 下的对应 Case JSON（优先用 `npm run test:draft-case` 起草脱敏草稿后人工完善转正），并补齐精准的 `watchPaths` 与 `fromFeedback` 溯源。若 `tests/real-device/blocks/registry.mjs` 现有积木无法表达新环境故障，在 `tests/real-device/blocks/` 新增跨平台积木、注册到 `registry.mjs` 并补隔离单测。
- **改源码后必须过静态契约门禁**：重构、重命名或删除被 `watchPaths` 引用的文件后，运行 `npm test` 确保全部 Case Schema、积木参数、夹具与 `watchPaths` 存在性校验通过。
- **发版前点将与 CI / AI 控费**：
  - 发版前优先按需触发 GitHub Actions 工作流 `.github/workflows/cloud-e2e.yml`（公开仓托管 VM 免费，默认 0 元本地 Mock 网关自动跑完 `preset=cloud` 全部 `cloudAuto: true` 项，支持 Windows / macOS / Linux，也可传 `since_ref` 按 `watchPaths` 走增量点将），随后仅在真机过完 `npm run test:plan -- --preset device-only` 的不可替代项（或按代码变动运行 `npm run test:plan -- --since <上个版本tag> --platform windows|macos|linux`）。
  - AI 救火编排测试默认通过本地 0 元 Mock HTTP 网关（`TOKEN_MATRIX_GATEWAY_URL` / `TOKEN_MATRIX_SITE_URL`）执行；真实大模型付费项仅在大版本且显式加 `--include-ai-live` 时运行。
  - 严守案例库控费上限：`alwaysRunOnRelease <= 10`、`liveSelected <= 3`（由 `npm test` 强制校验）。
- **公开仓库 PII 与密钥防泄露红线**：本仓为**公开仓库**，严禁向 `tests/real-device/cases/`、`fixtures/`、测试或 PR 提交任何真实 `userId`、`userEmail`、`keyFingerprint`、原始运行日志、`sk-` 密钥、Bearer Token 或个人本机绝对路径（路径一律使用 `~` / `$MANAGED_BIN_DIR` / `$APP_LOG_FILE` 占位符）。
- **真机执行安全锁**：严禁在未隔离的宿主机上跳过 `TM_REAL_DEVICE_TEST=1` / `--allow-host-mutation` 安全锁，所有单元测试必须在 `os.tmpdir()` / `tempfile::TempDir` 隔离目录中运行。

## 协作与 worktree

- 每个会话用自己的 worktree：`git worktree add ../matrix-setup-wt-<名字> -b <分支> origin/main`。主目录是所有会话共用的，里面可能有别的会话没提交的改动：不要在主目录里切分支、提交或丢弃别人的改动。
- worktree 用完就删：改动合入 `main` 后 `git worktree remove ../matrix-setup-wt-<名字> && git branch -D <分支>`；要补修从 `origin/main` 新开。每个 worktree 带着 `node_modules` 和 `target`，有上千 MB，不删就会越积越多。
- 会话中途退出留下的 worktree 用 `scripts/worktree-clean.sh` 清理：默认只列出哪些能删、哪些留着以及原因，加 `--apply` 才删。只删 `matrix-setup-wt-*` 里没有未提交改动、HEAD 已在 `origin/main`、没有进程在里面、12 小时没有 git 动作的。别的会话的 worktree 只通过这个脚本删。
