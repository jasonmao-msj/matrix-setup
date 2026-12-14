# Token Matrix 安装助手真机测试集与可扩展用例机制规范（Spec）

> 版本：v1.1（已与 `v0.4.0` 三仓上线版本完全对齐：`token2api` `2026.12.14.3`、`matrix` `2026.12.14.4`、`matrix-setup` `v0.4.0`）  
> 目标平台：**Windows（最高优先级）+ macOS**（Linux 暂不纳入，数据模型保留扩展位）  
> 适用范围：桌面安装助手上线前真机验收、用户反馈沉淀防回归、CI 与 AI 成本控制

---

## 整体方案一句话说明（先看这里）

我们要解决三个实际问题：**① 每次发版不敢全量测（太慢太贵）、不测又怕老用户电脑踩坑；② 线上收到的用户异常反馈修完就忘，后续改代码容易复发；③ 每次跑 CI 和 AI 修复容易烧掉大量算力和模型费用。**

核心解法是搭一套 **「案例库 + 积木库 + 点将台」** 的真机测试机制：

1. **案例库（每条用户反馈 = 1 个独立 JSON 小文件）**：收集到任何真实用户异常，只需按固定模板新增 1 个文件，写清“用户电脑原来什么样、怎么测、算修好的标准、关联了哪些代码”，不用改框架代码，无限横向扩展。
2. **积木库（可复用的“造现场”和“查结果”动作）**：把 90% 常见的脏环境（如旧 LiteLLM 配置、坏梯子、残缺文件、旧版冲突、目录占用）和自动检查（配置文件干净度、日志零泄露、PATH 优先级）做成通用积木。机器包办 **80% 的脏活**（备份 → 造脏环境 → 自动验收 → 测完还原真机），人只做 **20% 的关键点击与肉眼确认**。
3. **点将台（按改动自动挑用例 + 分档控费）**：发版前跑一条命令，系统自动对比本次改了哪些代码，只挑出命中的必跑 Case 生成本次发版清单；并且严格区分 **0 元自动体检 / 0 元安装包体检 / 低费真机主流程 / 受控 AI 救火专项**（AI 流程测试默认用 0 元假替身，仅大版本精选 2~3 条跑真实大模型）。

```text
  [线上用户反馈 / 自动报错 / 客服截图]
                  │  3 分钟填模板（拼现有积木）
                  ▼
    tests/real-device/cases/*.json  ◄──── npm test 静态校验防写错
                  │
     ┌────────────┴────────────┐
     ▼                         ▼
[点将台 run-plan]         [积木库 blocks/]
按 git diff / 套餐         自动备份 → 造现场 → 核验 → 还原
自动筛出本次必跑清单        (80% 机跑 + 20% 人工确认)
     │                         │
     └────────────┬────────────┘
                  ▼
     [本次发版真机验收报告 Markdown]（随 Release 存档）
```

---

## 一、范围收敛与成本控制模型

### 1.1 目标平台优先级
- **当前保障范围**：
  - **第一优先级（每次发版必测）**：`windows-x64`（Win 11 / Win 10）、`macos-arm64`（Apple Silicon）。
  - **第二优先级（发大版或升级底层工具时测）**：`macos-x64`（Intel Mac）、`windows-arm64`。
- **Linux 策略**：暂不纳入 CI、打包与真机测试集，节省构建算力；但 Case Schema 的 `platforms` 字段与积木分发接口保留 `"linux"` 扩展位，后续有用户需求时无需重构即可恢复。

### 1.2 四档测试套餐与费用门禁

| 套餐档位 | 标识值 (`tier`) | 触发时机 | 算力/AI 费用 | 核心职责 |
| --- | --- | --- | --- | --- |
| **① 自动基础体检** | `ci-basic` | 每次 PR / push 自动跑 | **0 元 AI 费** | Win + macOS CI 跑单测、前端构建、Playwright UI 回归、`cargo test`、Case 文件契约校验 |
| **② 安装包体检** | `bundle-check` | 改打包脚本 / 升级 5 大工具 / 发正式包 | **0 元 AI 费** | 核验打出来的 Win `.exe` / macOS `.dmg` 与瘦包组件 SHA-256、伴随文件完整、原生 CLI `--version` 可启动，不调任何大模型 |
| **③ 真机主流程验收** | `device-core` | 每次正式发版前必跑 | **极低**（仅短口令模型探针，每账号每次数毛钱内） | 在真实 Win / macOS 上走完安装、脏环境兼容、配置清洁度、打开 Orca 对话与恢复原配置；**严禁触发 AI 救火** |
| **④ AI 救火专项** | `ai-repair` | 改 `src-tauri/src/doctor/`、`src-tauri/src/repair.rs`、`src-tauri/src/site_config.rs`、服务端 SKILL 或发大版本时按需勾跑 | **受控**（见下条） | 专测安装中途自动兜底、卸载兜底、以及装完后常驻「AI 修复」按钮 |

### 1.3 AI 救火专项的双轨控费规则
`v0.4.0` 已在安装全阶段、单项卸载和常驻「AI 修复」接入了多 CLI 顺位 AI 兜底（`Codex → Claude Code → Antigravity`，最多 3 轮，每轮限时 120s）。若不做限制，批量跑故障注入会消耗大量 Token：

1. **框架正确性测试默认 0 元（`aiMode: "mock"`）——优先采用本地 Mock HTTP 网关方案**：
   - **为什么不直接往 `$MANAGED_BIN_DIR` 放假脚本？** 在 `v0.4.0` 完整安装流中，Stage 2 会按顺序用安装包里的真实 CLI 原子覆写 `$MANAGED_BIN_DIR`；如果只放假脚本进受管目录，测后面组件时前面的真 `codex` 会覆盖假脚本并真的调线上大模型烧钱。
   - **正确解法**：利用 `v0.4.0` 生产代码已原生放行本机回环的环境变量钩子——`TOKEN_MATRIX_GATEWAY_URL=http://127.0.0.1:<port>` 与 `TOKEN_MATRIX_SITE_URL=http://127.0.0.1:<port>`（分别位于 `models.rs:189`、`auth.rs:78`；自愈沙箱中的 Codex / Claude / Agy 均自动继承该地址），在积木层启动一个轻量本地 Mock HTTP 网关。
   - 用**真实 CLI 二进制 + 本地 0 元 Mock 网关**，可不花一分 Token 钱端到端测透：故障触发条件、多 CLI 顺位切换（如对 Codex 返回 401 逼退切到 Claude Code）、跳过故障组件自身、最多 3 轮迭代、返回“无操作假成功”检验**零信任复验拦截**、挂起响应检验 120s 超时强杀不留孤儿进程、真实 `REPAIR_SKILL.md` 注入、日志全量脱敏、截图上限（≤3 张、≤2 MiB）。
2. **真实大模型效果验收显式开关（`aiMode: "live"`）**：
   - 默认不运行；仅当命令行显式传入 `--include-ai-live` 时才启用。
   - 全案例库中常年保持 **最多 3 条**标记 `liveSelected: true` 的高代表性 Case（Windows 2 条 + macOS 1 条），避免每次大版本无节制烧额度。
3. **计费口径与探针补贴三态分流核验**：
   - **首次达标新用户**（`fresh-subsidy`，未退款真实充值 ≥ ¥10 且未领过补贴）：走 `/api/installer/probe/start` → `/finish` 一次性窗口（单用户最多开窗尝试 `PROBE_MAX_ATTEMPTS = 2` 次），验证 C 端 `consumer_payg_usage_daily` 零记录，结束后静默收到 `kind='redpack'`、`title='平台红包'` 退款（上限 ¥5，严禁出现“安装/补贴”文案）。
   - **已补贴老用户 / 未充够 ¥10 用户**（`already_subsidized` / `recharge_required`）：验证安装器**静默降级**为常规探针，不报错也不阻断安装。
   - **手动点「AI 修复」**：绝不调用 `/api/installer/probe/start`（`nonce = None`），按常规用量计费防薅羊毛。

### 1.4 真机安全红线（严防污染开发机）
- **双保险环境锁**：执行器修改任何用户目录（`~/.claude`、`~/.codex`、`~/.gemini`、`~/.cc-switch`、受管 `bin`、系统 PATH）前，必须同时满足：
  1. 显式传入 `--allow-host-mutation` 参数或设置环境变量 `TM_REAL_DEVICE_TEST=1`；
  2. 检测到存在有效的快照备份后才开始写入。
- **异常必还原**：任何 Case 执行中途报错、超时或用户按 `Ctrl+C`，必须在 `finally` 块中强制执行 `cleanup` 还原备份（含 Windows 注册表用户 `Path`），保证单台测试机可连续跑完所有 Case 且不留垃圾。

---

## 二、目录结构与仓库集成

```text
tests/
├── real-device-cases.test.ts            # 接入 npm test：校验所有 Case JSON 合法、积木与夹具存在
└── real-device/
    ├── README.md                        # 真机测试 5 分钟快速上手指南
    ├── schema/
    │   └── case.schema.json             # 标准化 Case 字段契约（JSON Schema）
    ├── cases/                           # 案例库（按 A~E 五大场景编号，一案一文件）
    │   ├── A01-clean-install.json
    │   ├── A02-deeplink-cold-and-warm.json
    │   ├── B01-claude-legacy-litellm.json
    │   ├── B02-codex-missing-companion.json
    │   ├── ...
    │   └── E03-upstream-ua-gateway-compat.json
    ├── fixtures/                        # 脏配置文件模板与静态测试素材（全脱敏，严禁含真实密钥）
    │   ├── claude-litellm-dirty.json
    │   ├── codex-deprecated-keys.toml
    │   ├── agy-broken-mcp.json
    │   ├── agy-conflict-settings.json
    │   └── repair-sample-screenshot.png
    ├── blocks/                          # 可复用积木库（零第三方重依赖，Node 22+ 原生实现）
    │   ├── registry.mjs                 # 积木注册表与参数校验器
    │   ├── snapshot.mjs                 # 主目录白名单路径 + Win 注册表 PATH 原子备份与还原
    │   ├── setup-files.mjs              # 文件/目录/软链/只读/伴随文件缺失/自定义配置目录积木
    │   ├── setup-env.mjs                # 坏代理/冲突环境变量/旧版 PATH 遮蔽/瘦包缓存隔离积木
    │   ├── setup-runtime.mjs            # CC Switch 脏库/PROXY_MANAGED/Win 占用进程与 MSI 锁
    │   ├── mock-server.mjs              # 本地 0 元 Mock HTTP 网关 & 模拟官网/下载源（复用原生 loopback 钩子）
    │   └── verify-auto.mjs              # 全部自动核验积木（配置清洁度/PATH/SHA-256/日志脱敏等）
    ├── run-plan.mjs                     # 点将台 CLI：自动筛选发版清单 + 真机交互/自动执行 + 生成报告
    └── reports/                         # 运行产出的本次发版验收报告（写入 .gitignore，不提交仓库）
```

---

## 三、标准化 Case 契约（Schema 详解）

每条测试 Case 都是 `tests/real-device/cases/` 下的一个独立 JSON 文件，命名规范：`<场景字母><两位序号>-<简短英文slug>.json`（例如 `B01-claude-legacy-litellm.json`；用户新反馈也可以先用 `B12-xxx.json` 顺序递增）。

### 3.1 字段定义

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `schemaVersion` | `1` | 是 | 契约版本号，便于未来平滑演进 |
| `id` | `string` | 是 | 全局唯一编号，与文件名一致（正则 `^[A-E][0-9]{2}-[a-z0-9-]+$`） |
| `title` | `string` | 是 | 一句话人话标题（≤ 60 字，非技术角色也能看懂） |
| `scene` | enum | 是 | 五大场景之一：`A-新用户` / `B-老用户脏电脑` / `C-网络与系统` / `D-AI救火与维护` / `E-发版与服务` |
| `tier` | enum | 是 | 成本档位：`ci-basic` / `bundle-check` / `device-core` / `ai-repair` |
| `status` | enum | 是 | 生命周期：`active`（启用）/ `draft`（草稿，默认跳过）/ `deprecated`（已废弃，需写原因） |
| `platforms` | `string[]` | 是 | 适用平台：`["windows", "macos"]` 子集（保留 `"linux"` 枚举位） |
| `alwaysRunOnRelease` | `boolean` | 是 | 是否属于“每次正式发版无论改了啥都必跑”的底线 Case |
| `watchPaths` | `string[]` | 是 | 代码路径前缀或 glob（如 `src-tauri/src/installer/ccswitch.rs`、`scripts/bundle-catalog.json`）；只要本次改动命中任意一条即自动勾选 |
| `tags` | `string[]` | 否 | 语义标签，用于预设套餐筛选（如 `["smoke", "claude", "ccswitch", "upstream-upgrade", "windows-only"]`） |
| `aiMode` | enum | 否 | 仅 `tier = "ai-repair"` 必填：`"mock"`（本地 0 元 Mock 网关）或 `"live"`（真实大模型） |
| `liveSelected` | `boolean` | 否 | 标记为大版本精选的真实 AI 验收 Case（全库建议 ≤ 3 条） |
| `accountProfile` | enum | 否 | 所需测试账号类型：`full`（老号三端全开，预期 `already_subsidized` 静默降级）/ `partial`（部分开通）/ `no-gpt`（无 GPT 权限）/ `no-balance`（余额不足或未充够 ¥10）/ `fresh-subsidy`（未退款实充 ≥ ¥10 且未领过补贴的新号） |
| `fromFeedback` | `object` | 否 | **用户反馈溯源卡**：`date`、`reportId`（反馈单号或报告 ID）、`os`、`appVersion`、`symptom`（用户原话/现象）、`rootCause`（一句话根因）、`fixedIn`（修复 PR/版本号） |
| `setup` | `BlockCall[]` | 否 | 测试前按顺序执行的“造现场”积木列表（空数组表示干净环境） |
| `action` | `object` | 是 | 驱动被测动作：`mode`（`"manual"` 人工操作安装包 / `"autorun"` 自动调用安装器验收通道）+ `steps`（清晰的人话操作指引数组） |
| `verifyAuto` | `BlockCall[]` | 否 | 测试后由机器自动执行的断言积木列表，每项产出 `PASS / FAIL + 详情` |
| `verifyManual` | `string[]` | 否 | 需测试人员肉眼确认的人话检查项（每项 ≤ 1 句话，尽量控制在 0~2 条） |
| `cleanup` | `BlockCall[]` | 否 | 测试结束（无论成败）执行的清理积木；默认隐式挂接 `restore_home_snapshot` |
| `timeoutSeconds` | `number` | 否 | 单条 Case 超时上限（默认 `300` 秒，与 5 分钟 SLA 对齐） |

### 3.2 完整 Case 样本 1：老用户脏配置（确定性主流程）

```json
{
  "schemaVersion": 1,
  "id": "B01-claude-legacy-litellm",
  "title": "老用户电脑原有 LiteLLM 配置，装完 Claude Code 必须能切 Opus",
  "scene": "B-老用户脏电脑",
  "tier": "device-core",
  "status": "active",
  "platforms": ["windows", "macos"],
  "alwaysRunOnRelease": true,
  "watchPaths": [
    "src-tauri/src/installer/ccswitch.rs",
    "src-tauri/src/installer/verify.rs",
    "src-tauri/src/models.rs"
  ],
  "tags": ["smoke", "claude", "ccswitch", "orca", "legacy-config"],
  "accountProfile": "full",
  "fromFeedback": {
    "date": "2026-12-14",
    "os": "macos",
    "appVersion": "0.3.2",
    "symptom": "安装后在 Orca 打开 Claude Code，/model 菜单里 Opus/Sonnet/Haiku 全锁死成同一个模型，用不了 Opus",
    "rootCause": "旧 LiteLLM 供应商键未清理 + 安装器硬写单值 ANTHROPIC_MODEL 导致 /model 被覆盖",
    "fixedIn": "PR #18 (v0.4.0)"
  },
  "setup": [
    { "block": "snapshot_home_paths", "paths": ["~/.claude", "~/.cc-switch"] },
    { "block": "write_file", "path": "~/.claude/settings.json", "fixture": "claude-litellm-dirty.json" },
    { "block": "seed_ccswitch_db", "legacyProvider": { "id": "litellm", "appType": "claude", "name": "LiteLLM", "isCurrent": 1 } }
  ],
  "action": {
    "mode": "manual",
    "steps": [
      "打开 Token Matrix 安装助手并登录全权限测试账号",
      "点击「一键安装」，等待全部完成且不触发 AI 救火"
    ]
  },
  "verifyAuto": [
    {
      "block": "json_keys_absent",
      "path": "~/.claude/settings.json",
      "keys": ["model", "modelOverrides", "apiKeyHelper", "env.ANTHROPIC_MODEL", "env.ANTHROPIC_SMALL_FAST_MODEL", "env.ANTHROPIC_API_KEY"]
    },
    {
      "block": "json_keys_present",
      "path": "~/.claude/settings.json",
      "keys": ["theme", "env.ANTHROPIC_AUTH_TOKEN", "env.ANTHROPIC_BASE_URL", "env.ANTHROPIC_DEFAULT_FABLE_MODEL", "env.ANTHROPIC_DEFAULT_OPUS_MODEL", "env.ANTHROPIC_DEFAULT_SONNET_MODEL", "env.ANTHROPIC_DEFAULT_HAIKU_MODEL"]
    },
    {
      "block": "ccswitch_db_assert",
      "appType": "claude",
      "expectCurrentId": "token-matrix",
      "expectPreservedIds": ["litellm"],
      "checkSettingsJsonPointer": true
    },
    { "block": "log_no_secret_leak" }
  ],
  "verifyManual": [
    "点「打开 Orca」进入 Claude Code，执行 /model 确认 Fable / Opus / Sonnet / Haiku 各自独立显示（Fable 不串写入 Opus），切到 Opus 发一句话能正常回复",
    "点「打开 CC Switch」确认 Claude 栏已自动选中 Token Matrix，且原 LiteLLM 卡片仍在"
  ],
  "cleanup": [
    { "block": "restore_home_snapshot" }
  ]
}
```

### 3.3 完整 Case 样本 2：AI 救火专项（0 元本地 Mock 网关测编排）

```json
{
  "schemaVersion": 1,
  "id": "D01-ai-heal-zero-trust-mock",
  "title": "AI 救火零信任防骗：AI 嘴硬报成功但实际没修好，必须拦截并标失败（0 元）",
  "scene": "D-AI救火与维护",
  "tier": "ai-repair",
  "status": "active",
  "platforms": ["windows", "macos"],
  "alwaysRunOnRelease": false,
  "watchPaths": [
    "src-tauri/src/doctor/",
    "src-tauri/src/repair.rs",
    "src-tauri/src/site_config.rs",
    "src-tauri/src/installer/mod.rs"
  ],
  "tags": ["ai-repair", "zero-cost"],
  "aiMode": "mock",
  "liveSelected": false,
  "accountProfile": "full",
  "setup": [
    { "block": "snapshot_home_paths", "paths": ["$MANAGED_BIN_DIR", "~/.claude"] },
    { "block": "start_mock_gateway", "behavior": "doctor_noop_lie_success", "mockSite": true },
    { "block": "place_dir_collision", "path": "$MANAGED_BIN_DIR/claude$EXE" }
  ],
  "action": {
    "mode": "autorun",
    "steps": [
      "由执行器注入 TOKEN_MATRIX_GATEWAY_URL 与 TOKEN_MATRIX_SITE_URL（均指向本地 0 元回环服务）并启动安装助手",
      "观察 Claude Code 安装遇阻后进入「自动修复 (1/3 -> 3/3)」，验证真 Codex 沙箱连入本地 Mock 网关且绝不产生线上 Token 消耗"
    ]
  },
  "verifyAuto": [
    { "block": "file_not_executable", "path": "$MANAGED_BIN_DIR/claude$EXE" },
    { "block": "log_contains", "patterns": ["doctor.trigger", "outcome=exhausted"] },
    { "block": "mock_gateway_assert", "minDoctorCalls": 1, "zeroUpstreamLeak": true },
    { "block": "log_no_secret_leak" }
  ],
  "verifyManual": [
    "确认界面把 Claude Code 标为未完成（绝不误报已就绪）"
  ],
  "cleanup": [
    { "block": "restore_home_snapshot" }
  ]
}
```

### 3.4 静态契约保护（纳入 `npm test`）
在现有 `npm test` 中增加 `tests/real-device-cases.test.ts`，每次 PR 在 1 秒内自动检查：
1. `cases/*.json` 全部符合 `case.schema.json`，无重复 `id` 且 `id` 与文件名一致；
2. 每条 `setup` / `verifyAuto` / `cleanup` 引用的 `block` 均已在 `blocks/registry.mjs` 注册且参数合法；
3. 引用的 `fixture` 文件真实存在于 `fixtures/` 且不含真实密钥形态（禁止出现非占位 `sk-` / 真实密码）；
4. `watchPaths` 中声明的路径在仓库内真实存在（防止代码重构改名后点将台规则 silently 失效）；
5. `aiMode: "live"` 且 `liveSelected: true` 的启用条目总数 ≤ 3（硬性防止大版本 AI 费用失控）。

---

## 四、可复用积木库规范（Blocks）

所有积木支持统一路径占位符自动跨平台解析：
- `~` → 真实用户主目录（Windows 走 `USERPROFILE`，macOS 走 `HOME`）
- `$MANAGED_BIN_DIR` → Windows `%LOCALAPPDATA%\TokenMatrix\bin` / macOS `~/.local/bin`
- `$APP_LOG_FILE` → Windows `%APPDATA%\com.tokenmatrix.setup\logs\setup.log`（注意为 Roaming `%APPDATA%`，非 `%LOCALAPPDATA%`）/ macOS `~/Library/Application Support/com.tokenmatrix.setup/logs/setup.log`
- `$COMPONENT_CACHE_DIR` → 瘦包预压缩组件缓存目录（可用环境变量 `TOKEN_MATRIX_COMPONENT_CACHE_DIR` 隔离至临时目录）
- `$EXE` → Windows `.exe` / macOS 空字符串

### 4.1 快照与安全还原积木（基石）
| 积木名 | 参数 | 行为说明 |
| --- | --- | --- |
| `snapshot_home_paths` | `paths: string[]`, `includeUserPath?: boolean` | 将涉及的文件/目录复制至临时隔离目录并记录原权限；若 `includeUserPath: true`，Windows 额外导出 `HKCU\Environment\Path` 的原始值与注册表类型（`REG_EXPAND_SZ` / `REG_SZ`），macOS 备份 `.zshrc`/`.bashrc`/`.profile` |
| `restore_home_snapshot` | 无 | 终止本 Case 启动的辅助进程（如占位锁进程），恢复所有已备份文件/目录（原不存在的新建项则删除），按原始注册表类型还原 Windows `Path` |

### 4.2 造现场积木（Setup Blocks，首批 14 块）
| 积木名 | 参数 | 覆盖的真实问题场景 |
| --- | --- | --- |
| `write_file` | `path`, `fixture` 或 `content` | 注入脏 `settings.json`、`config.toml`、`mcp_config.json`、`antigravity-cli/settings.json` 等 |
| `corrupt_file` | `path`, `kind: "truncated-json" \| "invalid-toml" \| "utf8-bom" \| "corrupt-sqlite"` | 模拟用户配置半截损坏、带 BOM、或 `cc-switch.db` 损坏 |
| `delete_file` | `path` | 模拟老版本漏装伴随文件（如删掉 `codex-code-mode-host$EXE`） |
| `set_readonly` | `path`, `readonly: boolean` | 模拟配置文件或目录只读/无写权限，触发配置落盘或安装阶段 AI 救火 |
| `place_dir_collision` | `path` | 在目标二进制文件路径建一个同名文件夹（如 `claude` 是目录），测试安装/卸载异常与 AI 兜底 |
| `place_broken_symlink` | `path`, `target` | 模拟用户乱改目录留下的失效软链，测试单项卸载 AI 兜底 |
| `seed_ccswitch_db` | `legacyProvider`, `proxyEnabled?: boolean`, `writeProxyPlaceholder?: boolean`, `customConfigDirs?: { claude?: string, codex?: string, agy?: string }` | 构造真实 schema 的 `cc-switch.db` 与 `~/.cc-switch/settings.json`，支持写入 `PROXY_MANAGED` 孤儿代理状态及自定义配置目录覆写（`claudeConfigDir`/`codexConfigDir`/`agyConfigDir`） |
| `set_proxy_env` | `url`（如 `http://127.0.0.1:19999`） | 为被测安装器注入失效本地代理（模拟梯子断连） |
| `set_conflict_env` | `vars: Record<string, string>` | 注入与网关打架的旧环境变量（如 `OPENAI_BASE_URL`、`ANTHROPIC_MODEL`、`ANTHROPIC_BASE_URL`、`ANTHROPIC_API_KEY`），验证探针与 `verify_orca_cli_readiness` 行为 |
| `place_shadow_cli_on_path` | `binaryName`, `fakeVersion` | 在临时目录放一个假旧版 CLI 并置于 PATH 中，验证安装后受管目录能否置顶盖过旧版 |
| `lock_running_exe` *(Win)* | `path` | 在 Windows 上起一个持有目标 `.exe` 运行锁的后台进程，验证热替换 `.old.<ts>.exe` 不报占用错 |
| `isolate_component_cache` | `preloadCorrupt?: boolean` | 注入独立 `TOKEN_MATRIX_COMPONENT_CACHE_DIR` 临时目录，可选预埋损坏缓存，验证瘦包按需下载、双重 SHA-256 校验与断点/重跑零流量缓存命中 |
| `start_mock_gateway` | `behavior: "doctor_noop_lie_success" \| "codex_401_fallback_claude" \| "hang_timeout" \| "probe_ok"`, `mockSite?: boolean` | 启动本地回环 0 元 Mock HTTP 网关/模拟官网，自动为被测进程注入 `TOKEN_MATRIX_GATEWAY_URL` 与 `TOKEN_MATRIX_SITE_URL`，用真实 CLI 二进制 0 Token 费测透 AI 救火全控制流 |
| `start_mock_download_origin` | `mode: "cos_timeout_fallback_upstream" \| "corrupt_sha256" \| "range_resume"` | 启动本地回环组件下载源并注入 `TOKEN_MATRIX_DOWNLOAD_BASE_URL`，验证瘦包（`thin`）多源回退、4 路并发 Range 分片、SHA-256 篡改拦截 |

### 4.3 自动核验积木（VerifyAuto Blocks，首批 14 块独立注册）
| 积木名 | 参数 | 核验内容 |
| --- | --- | --- |
| `file_exists` / `file_absent` / `file_not_executable` | `path` | 校验主程序、伴随运行库、备份文件 `.orig` / `.proxy-managed.bak` 存在、不存在或非可执行文件 |
| `json_keys_absent` | `path`, `keys: string[]` | 支持点路径（如 `env.ANTHROPIC_MODEL`），确认所有禁用/冲突旧键已被彻底清除 |
| `json_keys_present` | `path`, `keys: string[]`, `equals?: Record<string, any>` | 确认必填键与用户原有偏好键（如 `theme`、`hooks`）均完整保留且值合法 |
| `toml_assert` | `path`, `absentTopKeys`, `presentKeys` | 校验 `config.toml` 已清掉废弃顶层键且 `model_provider = "token_matrix"`、`model_catalog_json` 正确 |
| `ccswitch_db_assert` | `appType`, `expectCurrentId`, `expectPreservedIds`, `expectProxyDisabled?`, `checkSettingsJsonPointer?: boolean` | 只读查 `cc-switch.db` 与 `~/.cc-switch/settings.json`（含 `currentProviderClaude` / `currentProviderCodex` / `currentProviderAgy`）指针一致、旧供应商未删 |
| `cli_version_ok` | `binary`, `expectContains?` | 独立进程运行 `<cli> --version`，退出码为 0 且输出版本号 |
| `path_precedence_ok` | `binaryName` | 模拟新开终端 PATH 解析顺序，确认第一位命中的是 `$MANAGED_BIN_DIR` 而非旧版全局路径 |
| `windows_registry_path_type_ok` *(Win)* | `expectContains` | 查询 `HKCU\Environment\Path`，确认类型仍为 **`REG_EXPAND_SZ`** 且受管目录已置顶去重 |
| `log_no_secret_leak` | `extraSecrets?: string[]` | 扫描 `$APP_LOG_FILE` 全文，断言 0 明文密钥、0 `Bearer <token>`、0 `sk-` 泄露 |
| `log_contains` | `patterns: string[]` | 核验脱敏日志中记录了预期的关键阶段标记（如 `doctor.trigger`、`outcome=exhausted`、`outcome=healed`、上报回执） |
| `mock_gateway_assert` | `minDoctorCalls?`, `expectEngines?`, `expectProbeWindow?`, `zeroUpstreamLeak?` | 核验本地 Mock 网关收到的真实请求序列（引擎切换顺位、是否携带探针 `nonce`、手动 AI 修复未开窗、未向公网漏出流量） |
| `autorun_result_assert` | `expectOutcome`, `expectComponents?`, `expectMinProbes?` | 核验 `MATRIX_SETUP_AUTORUN_RESULT` 输出 JSON 中的总体状态、各组件状态及多模型探针清单 |

### 4.4 新积木拓展规范
遇到现有 30 块积木（2 快照 + 14 造现场 + 14 核验）拼不出来的全新用户环境问题时（预计占新反馈 < 10%）：
1. 在 `blocks/` 对应模块新增一个导出对象：`{ name, platforms, validate(params), run(ctx, params) }`；
2. 注册进 `blocks/registry.mjs`；
3. 为该积木补 1 条本地临时目录单测；
4. 之后所有新 Case 均可复用该积木。

---

## 五、首批真机案例全集规划（27 条，含全部已查实线上反馈与 v0.4.0 新机制）

按五大用户场景编号，直接对接 `v0.4.0` 真实代码与已查实的用户异常反馈（**发版必跑硬控为 10 条**，兼顾日常 15 分钟快速上线与大版本全面回归）：

### A 类：全新电脑的新用户（5 条）
| 编号 | 标题 | 平台 | 档位 | 发版必跑 | 来源/关注点 |
| --- | --- | --- | --- | --- | --- |
| **A01** | 干净电脑从瘦包下载、登录到一键安装全流程（强制 Orca、全 6 档多模型探针胶囊一致、<5 分钟） | Win/mac | `device-core` | **是** | 黄金路径；核对 `gpt` 2 + `claude` 4（含 `FABLE` 不串写 `OPUS`）+ `gemini` 3 全部胶囊与 `/api/installer/config` 一致 |
| **A02** | 系统安全放行：Win SmartScreen/Defender 与 macOS Gatekeeper 首次打开 | Win/mac | `device-core` | **是** | 签名校验 + macOS 去隔离零二次弹窗 |
| **A03** | 官网 Deep Link 冷启动与热启动（单实例聚焦 + 自动导入） | Win/mac | `device-core` | 否* | `tokenmatrix://connect?key=...`（改 `lib.rs`/deep-link 时自动命中） |
| **A04** | 部分授权账号（不跨档回填、未授权跳过不阻塞 Orca）与异常账号（密码错/余额不足） | Win/mac | `device-core` | **是** | 未授权不写对应 `ANTHROPIC_DEFAULT_*` |
| **A05** | 探针补贴三态分流（`fresh-subsidy` 零用量记录 + 静默「平台红包」/ `already_subsidized` 与未充 ¥10 静默降级）& 日志零密钥泄露 | Win/mac | `device-core` | **是** | 覆盖 `site_config.rs`；验证单用户 2 次开窗保护与脱敏底线 |

### B 类：装过旧软件/旧配置的老用户（9 条，真实事故最高发）
| 编号 | 标题 | 平台 | 档位 | 发版必跑 | 来源/关注点 |
| --- | --- | --- | --- | --- | --- |
| **B01** | 老用户原有 LiteLLM 的 Claude Code 配置 → 装完必须能切 Fable/Opus/Sonnet/Haiku | Win/mac | `device-core` | **是** | **真实反馈（v0.4.0 修）**；兼验宿主冲突 `ANTHROPIC_MODEL` 被 `verify_orca_cli_readiness` 识别 |
| **B02** | Codex 缺伴随运行文件（`codex-code-mode-host` 等）重装自动补齐 | Win/mac | `bundle-check` / `device-core` | 否* | **线上反馈 `43cdbeb0`**（改 `bundle/`、`cli.rs`、`bundle-catalog.json` 自动命中） |
| **B03** | 老用户 Codex `config.toml` 含 3 个废弃顶层键 → 自动清除零警告 | Win/mac | `device-core` | 否* | **Win 用户截图（v0.3.1 修）** |
| **B04** | Antigravity 遇第三方损坏 `mcp_config.json` 与冲突 `modelProvider` | Win/mac | `device-core` | **是** | **线上反馈 `6ef2a289`** |
| **B05** | 已有旧版桌面软件升级 vs 已有新版桌面软件直接复用不降级 | Win/mac | `device-core` | 否* | Orca 追新版 / CC Switch 守下限 |
| **B06** | CC Switch 托盘常驻（非代理）装完生效（含 `currentProviderAgy` 同步）+ 「恢复原配置」一键退回 | Win/mac | `device-core` | **是** | **真实反馈“新增配置没使用”** |
| **B07** | CC Switch 开本地代理（`PROXY_MANAGED`）运行中拦截 vs 孤儿代理自愈 | Win/mac | `device-core` | 否* | 隔离 `.proxy-managed.bak` 不污染 `.orig` |
| **B08** | 已有 npm/brew 全局旧版 CLI 被置顶覆盖 + 宿主冲突环境变量 + Win 运行中 `.exe` 热替换 | Win/mac | `device-core` | 否* | `verify_orca_cli_readiness` + PATH 置顶 + `.old.<ts>.exe` 热替换 |
| **B09** | CC Switch 设置了自定义配置目录（`claudeConfigDir` / `codexConfigDir` / `agyConfigDir`）读写与恢复 | Win/mac | `device-core` | 否* | **v0.4.0 新增 `resolve_ccswitch_config_dir_overrides` 防回归** |

*(注：标「否*」表示平时不强制全跑，只要改到 `watchPaths` 里对应代码就会被点将台自动拉入本次必测清单。)*

### C 类：复杂网络与特殊电脑环境（5 条）
| 编号 | 标题 | 平台 | 档位 | 发版必跑 | 来源/关注点 |
| --- | --- | --- | --- | --- | --- |
| **C01** | 电脑挂着失效本地代理（坏梯子）→ 登录/查更新/瘦包 COS 预压缩组件下载自动切直连 | Win/mac | `device-core` | **是** | **国内用户普遍反馈 + v0.4.0 thin 瘦包核心链路** |
| **C02** | Windows 中文空格用户名 + 非管理员账户 + `REG_EXPAND_SZ` PATH 保护 | Win | `device-core` | 否* | **PR #4 `msiexec 1619` 回归** |
| **C03** | Windows 装有微软 SDK 同名 `Orca.exe` 不误判 + MSI `1618` 锁等待 | Win | `device-core` | 否* | 排除 Microsoft Orca + 后台更新并发 |
| **C04** | macOS `/Applications` 无写权限自动降级到 `~/Applications` | mac | `device-core` | 否* | 非管理员 macOS 账户 |
| **C05** | 瘦包（`thin`）COS 未命中/超时自动回退上游 + 损坏缓存 SHA-256 拦截 + 二次重装缓存零流量复用 | Win/mac | `bundle-check` / `device-core` | 否* | **v0.4.0 发布实踩 COS 跨洋超时，改 `bundle/downloader.rs` 自动命中** |

### D 类：出故障后的 AI 救火与日常维护（5 条）
| 编号 | 标题 | 平台 | 档位 | 发版必跑 | 来源/关注点 |
| --- | --- | --- | --- | --- | --- |
| **D01** | AI 救火框架验证（0 元替身）：防 AI 嘴硬假成功、多 CLI 顺位切换、120s 超时强杀 | Win/mac | `ai-repair` (`mock`) | 否* | 0 Token 费验全套编排控制流 |
| **D02** | 真实 AI 救火（精选 1 · Win）：配置只读/目录冲突触发自动修复并通过独立验收 | Win | `ai-repair` (`live`, `liveSelected`) | 仅大版 | 受控消耗，验真实排障 + 服务端 SKILL |
| **D03** | 真实 AI 救火（精选 2 · macOS）：脏配置/阻塞触发自动修复并通过独立验收 | mac | `ai-repair` (`live`, `liveSelected`) | 仅大版 | 同上，核验不污染用户真实 `~/.codex` |
| **D04** | 装完后常驻「AI 修复」按钮：点选症状 + 上传截图（含超 3 张/超 2MB 拦截）+ 常规计费 | Win/mac | `ai-repair` (`mock`/`live`) | 否* | 验证不走免用量窗口防薅羊毛 |
| **D05** | 低版本打开弹出升级推荐 + 单项卸载 CLI（含用户乱改目录/坏软链触发 AI 兜底） | Win/mac | `device-core` / `ai-repair` | 否* | **PR #17 专项覆盖** |

### E 类：发版联动与服务兼容（3 条）
| 编号 | 标题 | 平台 | 档位 | 发版必跑 | 来源/关注点 |
| --- | --- | --- | --- | --- | --- |
| **E01** | 全界面按钮点击遍历（零 Tauri ACL 权限拦截）+ 手动反馈拿 36 位回执单号 | Win/mac | `device-core` | **是** | **v0.2.1 ACL & 反馈 400 回归** |
| **E02** | 自动上报量化安装报告在管理后台 `/api/admin/downloads/metrics` 可见且数据准确 | Win/mac | `device-core` | **是** | 覆盖 `site_config.rs`；核对 `components[].modelProbes` 与 `aiTasks` 入库 |
| **E03** | 升级 5 大工具版本后，实机对话并核查 `token2api` 无 `unknown_client` 误拦 | Win/mac | `device-core` | 升级必跑 | **线上反馈 `6ef2a289` + 线上拦截日志** |

> 统计：首批共 **27 条** Case（A 5 + B 9 + C 5 + D 5 + E 3），其中 `alwaysRunOnRelease: true` 严格控制在 **10 条**（A01/A02/A04/A05/B01/B04/B06/C01/E01/E02），日常发版 15 分钟内可走完；其余 17 条由 `watchPaths` 与 `--preset` 精准点将触发。

---

## 六、点将台（`run-plan.mjs`）工作机制

### 6.1 自动筛选本次发版清单（`plan` 模式）
支持按**代码变更**或**预设发版类型**自动点将，终端直接打印清晰清单，并可导出为本次发版的勾选 Markdown：

```bash
# 1. 按上次发版 tag 以来改过哪些文件，自动挑出必测 Case（最常用）
node tests/real-device/run-plan.mjs plan --since v0.4.0 --platform windows

# 2. 按预设发版类型挑用例：smoke | installer | upgrade | ai-repair | full
node tests/real-device/run-plan.mjs plan --preset upgrade --platform macos

# 3. 仅大版本时显式打开真实 AI 救火用例（默认始终关闭，防误烧钱）
node tests/real-device/run-plan.mjs plan --preset full --platform windows --include-ai-live
```

**筛选规则（简单、可预测）**：
1. 过滤掉 `status !== "active"` 和不包含目标 `platform` 的 Case；
2. 若未传 `--include-ai-live`，自动排除 `aiMode === "live"` 的 Case（并在底部提示“已跳过 N 条真实 AI 付费项，大版本请加 `--include-ai-live`”）；
3. 命中条件（满足任一即选中，并标注命中原因）：
   - `alwaysRunOnRelease === true`（标注：`[发版必跑]`）
   - `git diff --name-only <since>..HEAD` 中有文件匹配 `watchPaths`（标注：`[命中改动: ccswitch.rs]`）
   - 命中 `--preset` 对应标签集合（标注：`[预设套餐]`）
4. 输出结果自动按 `A → B → C → D → E` 排序，并给出预计耗时与 AI 费用提示（`0 元` / `极低` / `含 N 条真实 AI`）。

### 6.2 真机执行流程（`run` 模式）
在 Windows（PowerShell）或 macOS（Terminal）测试机上运行：

```bash
# 执行指定 Case 或直接跑刚刚生成的发版清单
TM_REAL_DEVICE_TEST=1 node tests/real-device/run-plan.mjs run --id B01-claude-legacy-litellm
TM_REAL_DEVICE_TEST=1 node tests/real-device/run-plan.mjs run --since v0.4.0
```

每条 Case 按以下固定状态机执行：

```text
1. 安全检查（必须显式开启 TM_REAL_DEVICE_TEST=1）
2. 执行 setup 积木（先快照备份，再造脏现场）
3. 执行 action：
   - manual 模式：打印清晰步骤（若 setup 启动了本地 Mock 网关，同时打印启动命令或自动带 env 拉起安装助手），等待测试者操作完按回车
   - autorun 模式：自动注入 MATRIX_SETUP_AUTORUN_RESULT + MATRIX_SETUP_E2E_KEY_STDIN=1 并经 stdin 传入测试 Key，全自动跑完 connect_and_plan_key -> run_full_install（可选 MATRIX_SETUP_AUTORUN_TEST_FEEDBACK=1）
4. 自动执行全部 verifyAuto 积木 → 打印每项 PASS / FAIL 与具体原因
5. 若有 verifyManual 项 → 逐条显示人话检查项，测试者输入 y / n / 备注
6. （finally 必执行）执行 cleanup 还原备份，确认真机回到干净态
7. 汇总写入 tests/real-device/reports/report-<version>-<platform>-<timestamp>.md
```

> **`autorun` 模式能力边界（对齐 `src-tauri/src/lib.rs:191-230`）**：  
> `MATRIX_SETUP_AUTORUN_RESULT` 启用后会跳过系统钥匙串写入（`credential.rs:14`），仅覆盖 `connect_and_plan_key -> run_full_install`（及可选反馈上报）。因此 **Deep Link（A03）、邮箱密码登录、系统安全弹窗（A02）、常驻「AI 修复」（D04）、单项卸载（D05）、全按钮遍历（E01）均固定使用 `mode: "manual"`**；其余脏环境主流程与 0 元 Mock 网关自愈测试均可优先支持 `mode: "autorun"` 提速。

### 6.3 发版验收单输出格式
每次跑完自动生成一份简洁 Markdown 验收报告，直接贴进发版 PR 或 Release Note 即可归档：
- 测试机信息（OS、架构、安装包版本与 SHA-256、测试时间、筛选条件）
- 总体结论（通过 / 失败 / 跳过数量、总耗时、是否运行了真实 AI 项）
- 逐条结果表（ID、标题、自动核验结果、人工确认结果、备注）
- 若有失败项：自动附带脱敏后的失败断言详情与 `setup.log` 尾部摘录

---

## 七、用户反馈 → 永久测试 Case 沉淀流程（SOP）

确保未来收集到的每一条有价值的用户反馈都能顺畅进入测试集，不依赖个人记忆：

### 五步沉淀闭环
1. **收集与去重**：
   - 来源：
     - ① 官网管理后台安装指标接口：`GET /api/admin/downloads/metrics?range=7d|30d|all&filter=failed|ai_fallback&page=1&pageSize=20`（使用后台签发的 `x-api-key` + `downloads.read` 权限，仅返摘要），再按行主键 **UUID**（非客户端 `reportKey`）拉取 `GET /api/admin/downloads/metrics/:id` 获取完整 `logs`、`components[].modelProbes`、`aiTasks`、`errorMessage`；
     - ② `/v1/feedback` 诊断单（`token2api` 目前仅支持 `POST /v1/feedback` 落盘主机 `DATA_DIR/feedback/*.json`，无 HTTP GET 接口，Phase 3 脚本按“读取本地导出的反馈 JSON 文件”模式接入）；
     - ③ 客服/微信群截图；④ `token2api` 客户端拦截日志。
   - 先查现有 `cases/` 是否已有同类场景；若已有，只补充 `verifyAuto` 断言或更新 `fromFeedback` 备注，不重复建 Case。
2. **公开仓库脱敏硬门禁（强制执行）**：
   - **`matrix-setup` 为公开仓库**，而 `/api/admin/downloads/metrics/:id` 返回中含 `userId`、`userEmail`、`keyFingerprint`，且 `errorMessage` / `logs` 中可能残留邮箱、内网代理域名或本机用户名。
   - 任何从线上报告起草的 Case 必须：① 强制剥离 `userId` / `userEmail` / `keyFingerprint`，`fromFeedback` 只留脱敏 `reportId`、OS、版本和抽象后的症状描述；② **严禁将原始 `logs` 落盘进 `cases/*.json` 或 `fixtures/`**；③ 写入后强制经 `npm test` 密钥/邮箱/本机绝对路径正则门禁检查，且初始状态固定为 `status: "draft"`，经人工复核后再改为 `active`。
3. **提取三要素（3 分钟内完成）**：
   - **现场**：用户电脑安装前有什么特殊文件、软件、网络或权限？
   - **动作**：用户点了什么（首次安装 / 重装 / 卸载 / AI 修复）？
   - **标准**：修好后文件、界面、对话分别应该长什么样？
4. **落盘成文件（人工填模板，或直接把反馈丢给 AI 生成）**：
   - 在 `tests/real-device/cases/` 新建 1 个 JSON 文件，写好 `fromFeedback` 溯源与 `watchPaths`；
   - 尽量用现有 30 块积木拼装；若属于全新系统故障，顺手在 `blocks/` 补 1 块通用积木。
5. **随修复 PR 一同合入**：
   - 约定：**“修一个真实用户线上 Bug，尽量在同一个 PR 里附带新增或加强对应 Case JSON”**。
   - 跑 `npm test` 通过契约校验，下一次发版点将台就会自动保护这条场景永不复发。

### 案例库长期保鲜（防臃肿）
- **发版必跑（`alwaysRunOnRelease: true`）严控在 ≤ 10 条**，保证日常小发版 15 分钟内能测完。
- 其余真实反馈 Case 靠 `watchPaths` 精准触发——**只有动到相关模块才拉出来跑**。
- 当某功能彻底下线（例如历史版本曾有的“取消勾选 Orca”），不直接硬删历史记忆，将 `status` 改为 `"deprecated"` 并注明原因，后续定期归档清理。

---

## 八、真机测试前置环境与账号基线

要让测试集随手就能开跑，建议固定准备以下两样资产：

### 8.1 标准化测试机快照（推荐使用 VMware / Parallels / Hyper-V 快照，测完秒回滚）
- **Windows 11 x64（普通非管理员账户 + 管理员账户各一）**：预装好干净快照；无需预置脏文件（脏环境全部由 `setup` 积木秒造）。
- **macOS arm64（普通标准账户）**：干净快照（建议建一个专门的 macOS 测试用户账户跑，不碰主力开发账户）。

### 8.2 五组固定测试账号（`accountProfile`）
| 账号档位 | 权限配置与前置条件 | 用途与预期行为 |
| --- | --- | --- |
| `full` | 开通 GPT + Claude + Gemini 三端、余额充足、**已领过首次补贴的老测试号** | 日常反复回归主流程、脏配置兼容、多模型验收；预期 `/api/installer/probe/start` 返回 `already_subsidized` 并**静默降级**为常规探针（不报错） |
| `partial` | 仅开通 2 端（如 Codex + Claude，不开 Agy） | 验证未授权组件自动跳过、不跨档回填且不阻塞打开 Orca |
| `no-gpt` | 仅开通 Claude（无 GPT 授权） | 验证多 CLI 顺位切到 Claude Code 兜底 |
| `no-balance` | 余额为 0（或实充 < ¥10） | 验证余额不足提示，以及未充够 ¥10 时探针窗口返回 `recharge_required` 并静默降级 |
| `fresh-subsidy` | **未退款实充 ≥ ¥10 且从未领过首次补贴的新号**（按需新建；注意单号最多 `PROBE_MAX_ATTEMPTS = 2` 次开窗，勿在中途反复强杀） | 验收首次安装免用量探针窗口（`consumer_payg_usage_daily` 零记录）+ 结束后静默发放 `title='平台红包'`（上限 ¥5） |

---

## 九、分阶段实施路线图（可拆分为 4 个独立可合并 PR）

| 阶段 | 交付内容 | 验收门禁 | 预期收益 |
| --- | --- | --- | --- |
| **PR 0（已就绪）：降本 + Spec 定稿** | 合并当前 `chore/drop-linux-ci`：移除 `ci.yml` 与 `offline-bundle.yml` 的 Linux 构建矩阵（Playwright 迁至 `macos-latest`，保留 `bundle-catalog.json` Linux 条目以便未来恢复）+ 合入本 Spec v1.1 | GitHub Actions `Verify (windows-latest)` & `Verify (macos-latest)`（含 Playwright UI）全绿 + `npm test` 通过 | 立即节省 1/3 CI 与发版构建/COS 传包耗时，且不影响官网动态资产映射 |
| **Phase 1：骨架 + 案例库 + 点将台筛选** | `schema/case.schema.json`、首批 **27 条** Case JSON + 脱敏夹具、`tests/real-device-cases.test.ts`（含 PII/密钥门禁与 `watchPaths` 存在性校验，接入 `npm test`）、`run-plan.mjs plan`（`--since` / `--preset` / `--platform` / `--include-ai-live` + 导出发版勾选 Markdown） | `npm test`、`npm run build` 全绿；实跑 `run-plan.mjs plan --since v0.3.2` 验证命中准确性 | 立刻拥有按改动自动点将的发版真机清单，新用户反馈 3 分钟即可按契约入库 |
| **Phase 2：积木库 + 0 元 Mock 网关 + 真机执行器** | `blocks/` 全部 30 块跨平台积木（含 Win 注册表 `REG_EXPAND_SZ` 快照还原 + macOS 快照）、`mock-server.mjs`（本地 0 元回环网关/模拟官网/模拟下载源）、`run-plan.mjs run`（双保险环境锁、`finally` 强制还原、manual/autorun 双模式、Markdown 验收单生成）+ 积木单测（在 `os.tmpdir()` 隔离执行） | `npm test` 全绿 + 在隔离临时目录跑通全部 30 块积木单测 + 本机（macOS）与 Win 测试机各实跑 1 条脏配置 & 1 条 0 元 Mock AI 救火闭环 | 真机测试 80% 动作一键自动化，AI 编排测试 0 Token 费，测完自动复原真机 |
| **Phase 3：线上反馈一键起草 Case** | `scripts/draft-case-from-report.mjs`：支持两种输入——① `x-api-key`（`downloads.read`）对接 `/api/admin/downloads/metrics` & `/:id`（UUID）；② 读取本地导出的 `/v1/feedback` JSON 文件；自动执行公开仓 PII 强脱敏并生成 `status: "draft"` 的 Case 模板 | 离线单测覆盖脱敏门禁（断言剔除 `userId`/`userEmail`/`keyFingerprint`/原始 `logs`/密钥/邮箱）+ `npm test` 通过 | 彻底打通「线上报错 → 自动起草脱敏 Case → 人工复核转正」闭环 |
