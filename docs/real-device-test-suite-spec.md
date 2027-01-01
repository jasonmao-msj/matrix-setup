# Token Matrix 安装助手真机与云端 E2E 测试集规范（Spec）

> 目标平台：**Windows（最高优先级）+ macOS + Linux（x64 / arm64）**  
> 适用范围：云端 VM 0 元自动回归、发版前真机点将验收、线上用户异常反馈防回归沉淀、CI 与 AI 成本控制

---

## 一、设计目标与三层执行架构

通过 **「标准化案例库（`cases/*.json`）+ 跨平台积木库（`blocks/*.mjs`）+ 点将与执行引擎（`run-plan.mjs`）」** 解决三个核心问题：
1. **防假阳性**：框架与 `npm test` 静态契约强制要求所有自动验收 Case 具备真实可执行程序、显式终态断言（`autorun_result_assert`）与干净快照隔离，禁止静默跳过或仅凭进程退出码 `0` 判绿。
2. **防复发**：每一条真实用户线上异常反馈都沉淀为独立 JSON Case，绑定源码 `watchPaths`，后续改动相关文件自动触发点将。
3. **控成本**：公开仓 GitHub Actions 云端 VM 配合本地 0 元回环 Mock 网关自动覆盖全部无 GUI/提权依赖的核心、脏电脑与 AI 排障控制流（各平台条数以 `npm run test:plan -- --preset cloud` 为准）；真机只跑物理不可替代的 `device-only` 项；真实大模型付费项默认关闭。

```text
tests/
├── real-device-cases.test.ts      # npm test 静态强门禁：Schema、积木参数、watchPaths、防假阳性契约、PII/密钥防泄露
├── real-device-blocks.test.ts     # 积木库与执行器防假阳性隔离单测（os.tmpdir()，零宿主机副作用）
├── draft-case.test.ts             # 线上报告转草稿 Case 强脱敏单测
└── real-device/
    ├── README.md                  # 快速上手命令速查
    ├── schema/case.schema.json    # Case JSON Schema 契约
    ├── cases/*.json               # 按 A~E 五大场景组织的独立案例文件
    ├── fixtures/*                 # 全脱敏脏配置模板与测试截图素材
    ├── lib/case-loader.mjs        # 案例加载、静态防假阳性校验、点将筛选与 PII 扫描器
    ├── blocks/                    # 跨平台快照、造脏现场、本地 0 元 Mock 网关/下载源、自动断言积木
    │   ├── paths.mjs              # 跨平台标准路径与占位符解析
    │   ├── registry.mjs           # 积木注册表与参数校验入口
    │   ├── snapshot.mjs           # 文件/目录/NTFS Junction + Win REG_EXPAND_SZ Path + Unix Shell 快照与渐进重试还原
    │   ├── setup-files.mjs        # 脏文件、损坏配置、只读权限、目录冲突、失效软链
    │   ├── setup-env.mjs          # 失效代理、冲突环境变量、旧版 PATH 遮蔽（含用户 Shell 持久化）、组件缓存损坏注入
    │   ├── setup-runtime.mjs      # CC Switch 脏库/PROXY_MANAGED/自定义目录覆写、Windows 原生 PE 运行锁
    │   ├── sqlite-helper.mjs      # 跨平台 SQLite 读写封装（优先 Node 内置 node:sqlite，旧版回退 python3 sqlite3）
    │   ├── mock-server.mjs        # 本地 0 元回环网关 & 模拟官网（/api/downloads、/api/installer/{config,balance,probe/*,reports}、/api/plugin/oauth/exchange-installer、/v1/feedback、多引擎 AI 响应）与组件下载源
    │   └── verify-auto.mjs        # 文件/JSON/TOML/SQLite/CLI 启动/真实登录 Shell 与注册表 PATH 顺位/日志脱敏/Mock 请求与回执断言
    ├── run-plan.mjs               # 点将台（plan）与云端/真机执行器（run）
    └── reports/                   # 运行生成的 Markdown 验收报告（.gitignore 忽略）
```

---

## 二、分层套餐、云端边界与控费红线

### 2.1 四档 `tier` 与双轨 AI 控费

| `tier` | 触发时机 | 模型费用 | 职责 |
| --- | --- | --- | --- |
| `ci-basic` | 每次 PR / push | 0 元 | Node 契约与积木单测、前端构建、三平台 Playwright UI 回归、Rust 单测（含前后端 TS/Rust 序列化字段对齐） |
| `bundle-check` | 打包流水线 / 升级 6 大制品 | 0 元 | 核验安装包及 `thin` 预压缩组件双重 SHA-256、伴随文件完整性与原生 CLI `--version` 启动 |
| `device-core` | 云端 VM 回归 / 发版前真机验收 | 0 元（云端 Mock）或极低（真机探针） | 干净安装、老用户脏配置迁移、CC Switch 联动与往返切换、PATH 置顶、Win 热替换、COS 回退与缓存校验 |
| `ai-repair` | 改 `doctor/`、`repair.rs`、`site_config.rs` 或发大版 | 默认 0 元（`aiMode: "mock"`） | 自动 AI 兜底、多引擎顺位切换、零信任防假成功拦截、常驻「AI 修复」（含多模态截图与禁开免费窗） |

- **0 元 Mock 网关机制**：生产代码原生允许回环环境变量 `TOKEN_MATRIX_GATEWAY_URL`、`TOKEN_MATRIX_SITE_URL` 与 `TOKEN_MATRIX_DOWNLOAD_BASE_URL`。`start_mock_gateway` / `start_mock_download_origin` 在积木层启动本地 HTTP 服务，驱动**真实 CLI 二进制**走完完整安装、探针、更新检查、反馈上报与 AI 修复工具调用，零公网 Token 消耗。
- **真实 AI 与发版必跑硬上限（`npm test` 强制校验）**：
  - 全库 `alwaysRunOnRelease: true` 启用案例 **≤ 10 条**；
  - 全库 `aiMode: "live"` 且 `liveSelected: true` 启用案例 **≤ 3 条**（默认跳过，仅显式传 `--include-ai-live` 时运行）；
  - 探针免扣窗口核验：首次达标新号（`fresh-subsidy`，未退款实充 ≥ ¥10 且未耗尽终身预算，单号终身预算上限 ¥5 / 120 次 / 最多 `PROBE_MAX_ATTEMPTS = 5` 次开窗，30 分钟 TTL 可续期至 60 分钟）由网关直免扣且零扣费不入账（`consumer_payg_usage_daily`/`consumer_payg_usage_hourly`、零钱/平台红包与 Orca 钱包显示均零变动，仅独立探针审计表 `consumer_payg_probe_logs` 与 `installer_subsidies` 记录成本）；已耗尽老号与未充够 ¥10 号静默降级为单轻量模型探测；常驻手动「AI 修复」绝不调用 `/api/installer/probe/start`。

### 2.2 云端自动验收（`cloudAuto: true`）与真机专属（`device-only`）边界

- **`cloudAuto: true`（由 `.github/workflows/cloud-e2e.yml` 全自动执行）**：覆盖后端状态机、瘦包下载/COS Range 断点续传与缓存校验（`C05`/`C06`）、配置清洗与往返切换、内嵌 Orca 钱包插件只读交接指纹绑定与去重升级（`B16`）、注册表/Shell `PATH` 置顶、Windows 原生 PE 进程锁热替换（`.old.<ts>.exe`）、多 CLI 顺位 AI 自愈与探针路径重解析（`D01`/`D07`）、常驻「AI 修复」会话（含截图透传）、更新检测、量化报告与 `/v1/feedback` 回执校验。
- **`device-only`（`cloudAuto` 未开启且非 `aiMode: "live"`，必须在物理真机或桌面 VM 人工确认）**：
  1. 系统级安全弹窗与签名体验（Windows SmartScreen / Defender、macOS Gatekeeper 去隔离零二次弹窗：`A02`）；
  2. 浏览器 `tokenmatrix://connect` 冷热启动单实例唤起（`A03`）；
  3. 线上真实账本免扣探针三态分流、独立 `consumer_payg_probe_logs` 隔离与 Orca 钱包零变动（`A05`）；
  4. 本机真实桌面软件（Orca / CC Switch）跨版本覆盖升级与温和退出 UI 交互（`B05`、`B14`）；
  5. 国内真实坏代理网络直连回退（`C01`）、Windows 中文空格用户名与非管理员权限（`C02`）、Microsoft SDK 同名 `Orca.exe` 与 MSI `1618` 锁（`C03`）、macOS 非管理员 `~/Applications` 降级（`C04`）；
  6. 全界面真实点击遍历与 Tauri ACL 交互（`E01`）、线上 `token2api` 真实客户端 UA 白名单对话（`E03`）。

---

## 三、标准化路径占位符与 Case 契约

### 3.1 跨平台路径占位符（`blocks/paths.mjs`）

严禁在 Case 或夹具中硬编码个人绝对路径，统一使用以下占位符：
- `~` / `$HOME`：用户主目录（Windows `USERPROFILE` / macOS & Linux `HOME`）
- `$MANAGED_BIN_DIR`：跨平台官方标准用户级 CLI 目录 `~/.local/bin`（Claude Code、Antigravity CLI 及 macOS / Linux Codex 入口）
- `$CODEX_BIN_DIR`：Codex CLI 官方可见目录（Windows `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin` / macOS & Linux `~/.local/bin`；快照 `~/.codex` 或 `$MANAGED_BIN_DIR` 时在 Windows 上自动联动保护 `$CODEX_BIN_DIR`）
- `$APP_LOG_FILE`：Windows `%APPDATA%\com.tokenmatrix.setup\logs\setup.log` / macOS `~/Library/Application Support/com.tokenmatrix.setup/logs/setup.log` / Linux `~/.local/share/com.tokenmatrix.setup/logs/setup.log`
- `$COMPONENT_CACHE_DIR`：瘦包组件缓存目录（支持 `TOKEN_MATRIX_COMPONENT_CACHE_DIR` 隔离）
- `$TMP_DIR`：当前 Case 专属临时目录（结束后自动清理）
- `$EXE`：Windows `.exe` / macOS & Linux 空字符串

### 3.2 `action` 自动执行能力与防假阳性门禁

`case.schema.json` 支持两类 `action.mode`：
- `"manual"`：打印操作步骤并在需要时注入 Mock 环境变量，由测试者实机点击后执行 `verifyAuto` + `verifyManual`。
- `"autorun"`：通过 `MATRIX_SETUP_AUTORUN_RESULT` 与 stdin 密钥管道无头驱动真实安装包主程序，支持以下 `autorunAction`：
  - `install`（默认完整安装）、`connect_only`（仅鉴权规划）、`install_then_restore`（安装后一键恢复原配置）；
  - `install_then_switch:<cli>` 与 `install_then_switch_roundtrip:<cli>[:<providerId>]`（`<cli>` 为 `codex` / `claude` / `agy` / `grok`；安装后单向或 `TM -> 原配置 -> TM` 往返切换 CLI 配置，可指定目标供应商）；
  - `install_then_repair:<component>` 与 `repair:<component>`（走生产前端一致的 `start_ai_repair_session` 交互式修复会话，支持 `preInstall` + `postPreInstallSetup` 先干净安装再注入脏现场，并支持 `repairIssueIds`、`repairDescription`、`repairImages`）；
  - 可选附加开关：`checkUpdate: true`（核验启动 `check_for_updates` 结果）、`testFeedback: true`（核验 `submit_feedback` 36 位 UUID 回执）、`repeatRuns` / `repeatResetPaths`（多轮幂等/缓存复用核验，如 `C05`）。

**防假阳性硬性规则（由 `case-loader.mjs` 与 `run-plan.mjs` 双重强制）**：
1. `status: "active"` 且 `cloudAuto: true` 的 Case 必须为 `action.mode === "autorun"`，且 `verifyAuto` 必须包含显式声明了 `expectOutcome` 或 `expectReady` 的 `autorun_result_assert`（严禁仅校验 `expectAction`）；
2. `action.mode === "manual"` 的 Case 禁止配置 `testFeedback` / `checkUpdate` / `autorunAction` 等仅在无头通道生效的死字段；
3. 执行器运行任何 `autorun` 或 `--cloud` 用例时若未提供有效 `--executable`（或 `DESKTOP_EXECUTABLE`），立即报错判败，绝不静默跳过；
4. 若未显式配置 `autorun_result_assert`，执行器默认要求回执 `ready === true && actionOk !== false && !error`，任何后台 panic 或子阶段报错均直接判败。

---

## 四、场景分类与线上反馈沉淀 SOP

案例库按五大场景编号（`A-新用户`、`B-老用户脏电脑`、`C-网络与系统`、`D-AI救火与维护`、`E-发版与服务`），实时全量清单直接通过点将台查询（不在此重复维护静态表格）：

```bash
npm run test:plan -- --preset full --platform windows --include-ai-live
npm run test:plan -- --preset cloud --platform windows
npm run test:plan -- --preset device-only --platform macos
```

### 线上用户异常 → 永久回归 Case 五步闭环

1. **去重定位**：从官网后台 `GET /api/admin/downloads/metrics`（`downloads.read` 权限）、本地导出的 `/v1/feedback` JSON 或用户反馈定位根因；若已有同类 Case 则直接强化其 `verifyAuto` 断言。
2. **强脱敏起草**：运行 `npm run test:draft-case`（支持 `--from-metrics <uuid>`、`--from-metrics-file`、`--from-feedback-file`）自动剥离 `userId`、`userEmail`、`keyFingerprint` 与原始 `logs`，生成 `status: "draft"` 骨架。**严禁向公开仓写入任何真实用户信息、密钥、私网地址或个人绝对路径。**
3. **补全积木与断言**：复用 `tests/real-device/blocks/registry.mjs` 已有积木（不足时新增跨平台积木并在 `tests/real-device-blocks.test.ts` 补隔离单测）；凡不依赖系统弹窗/真实外网/提权的场景一律实现 `mode: "autorun"` + `cloudAuto: true` + `autorun_result_assert`。
4. **本地与云端核验**：将 `status` 改为 `"active"`，运行 `npm test` 通过全部静态契约与 PII 扫描门禁；随修复代码在**同一个 PR** 提交。
5. **真机安全锁**：在真实开发机/测试机执行 `run-plan.mjs run` 时，必须显式开启 `TM_REAL_DEVICE_TEST=1`（或 `--allow-host-mutation`），由 `snapshot_home_paths` 与 `finally` 中的 `restore_home_snapshot` 保证异常必还原。
