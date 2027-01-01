# 扩展新 CLI 平台接入指南

本仓库采用**表驱动组件描述符 + 确定性引擎 + 隔离探针**架构，面向未来新增第 5、第 6 个官方 CLI 平台（如继 `Codex CLI` / `Claude Code` / `Antigravity CLI` / `Grok Build` 之后的下一代官方编程助手）提供统一接入规范。

---

## 1. 架构核心：单一元数据真相源

所有组件的核心静态元数据集中定义于 [src-tauri/src/bundle/mod.rs](../src-tauri/src/bundle/mod.rs) 的 `COMPONENT_DESCRIPTORS` 表与 `ComponentId` 枚举中：

- `wire_id`：跨仓库锁定的唯一小写线协议 ID（如 `"grok"`）。
- `title`：展示标题（如 `"Grok Build"`）。
- `is_cli`：是否属于 CLI 编程助手（区别于桌面应用 `CC Switch` / `Orca`）。
- `binary_stem`：无扩展名的主二进制命令名（Windows 自动追加 `.exe`）。
- `model_family`：网关 `GET /v1/models` 中的模型家族标识（如 `"grok"`）。
- `accepted_tools`：网关模型目录 `tools` 数组中被接受的工具别名列表（小写、下划线已自动归一化为短横线）。
- `ccswitch_app_type` / `ccswitch_pointer_key` / `ccswitch_config_dir_key`：与 `farion1231/cc-switch` 数据库 `providers.app_type` 与 `~/.cc-switch/settings.json` 完全对齐的键名。
- `default_fallback_model`：离线或降级时的兜底主模型名。

通过 `ComponentId::CLIS`、`ComponentId::DESKTOPS`、`ComponentId::ALL` 与 `id.descriptor()`，模型规划、安装编排、状态账本、修复路由与命令参数解析自动遍历全量组件，无需散落维护多份硬编码枚举数组。

---

## 2. 接入一个新 CLI 平台的最小改动清单

1. **组件元数据（Rust）**
   - [src-tauri/src/bundle/mod.rs](../src-tauri/src/bundle/mod.rs)：在 `ComponentId` 新增枚举成员、在 `COMPONENT_DESCRIPTORS` 追加描述符，并更新 `ALL` / `CLIS` 与 `from_wire_id`。
2. **动态模型配置与版本约束（Rust）**
   - [src-tauri/src/site_config.rs](../src-tauri/src/site_config.rs)：`ProbeModelsByFamily` 与 `ClientConstraintsConfig` 已内置 `#[serde(flatten)] extra` 动态扩展桶；若需强类型字段，直接追加具名字段并在 `default_repair_config()` 补充 SKILL 章节与故障预设。
   - [src-tauri/src/models.rs](../src-tauri/src/models.rs)：在 `ModelPlan` 增加字段（通过 `build_agent_plan_from_descriptor` 构建），按需在 `extract_model_version_and_date` / `candidate_rank_key` 补充该家族版本号与档位排序规则。
3. **制品清单与构建脚本（Node + Rust 下载器）**
   - [scripts/bundle-catalog.json](../scripts/bundle-catalog.json)：追加新组件全部 6 个目标平台（`windows-x64` / `windows-arm64` / `macos-arm64` / `macos-x64` / `linux-x64` / `linux-arm64`）的 `version`、`format`（支持 `binary` / `gz_binary` / `archive_binary` / `codex_package`）、`filename`、`url` 与真实 `sha256`。
   - [scripts/update-catalog.mjs](../scripts/update-catalog.mjs)：新增 `resolve<Platform>` 自动巡检解析器。
   - [src-tauri/src/bundle/downloader.rs](../src-tauri/src/bundle/downloader.rs)：已原生支持 `gzip`（`flate2`）、`zstd`（纯 Rust `ruzstd`）与 `none` 原样流的双重 SHA-256 校验，一般无需改动。
4. **官方原生落盘与 PATH（Rust）**
   - [src-tauri/src/installer/preflight.rs](../src-tauri/src/installer/preflight.rs) & [src-tauri/src/installer/cli.rs](../src-tauri/src/installer/cli.rs)：按官方安装脚本规范定义标准二进制路径（若非 `~/.local/bin`，同步加入 `official_cli_path_dirs`）并实现原子安装与 Windows 运行中热替换。
   - [src-tauri/src/installer/env.rs](../src-tauri/src/installer/env.rs)：在 `detect_shadowed_cli_binaries` 追加阴影路径检测目标；`ensure_user_paths` 会一次性将所有官方目录写入单个 `# >>> token-matrix setup >>>` 区块。
5. **CC Switch 静默落盘、Live 配置同步与媒体 MCP 注册（Rust）**
   - [src-tauri/src/installer/ccswitch.rs](../src-tauri/src/installer/ccswitch.rs)：先以 `farion1231/cc-switch` 源码核实 `app_type`、`settings_config` Schema 与 `*ConfigDir` / `currentProvider*` 键名，再实现 `write_<cli>_live`、`is_<cli>_*_token_matrix`、代理占位检测、DB Upsert、切回/恢复原配置及单组件卸载清理。
   - [src-tauri/src/installer/tm_media.rs](../src-tauri/src/installer/tm_media.rs)：在 `sync_tm_media_mcp_configs`、`cli_mcp_config_matches` 与 `remove_tm_media_mcp_configs` 中补齐该 CLI 的 MCP 配置文件与条目格式；如需让 `tm-media` 从该 CLI 配置读取凭据，同步修改 [src-tauri/crates/tm-media/src/credentials.rs](../src-tauri/crates/tm-media/src/credentials.rs)。
6. **四关确定性验收与隔离探针（Rust）**
   - [src-tauri/src/installer/verify.rs](../src-tauri/src/installer/verify.rs)：补齐 `verify_cli_version`、`verify_orca_cli_readiness`（关 3 配置清洁 + 宿主环境变量冲突提醒）与 `probe_agent_connection`（关 4 隔离沙箱 + 注入 `X-TM-Install-Probe` 免扣请求头）。
7. **老用户平滑升级与编排流水线（Rust）**
   - [src-tauri/src/state.rs](../src-tauri/src/state.rs)：递增 `CURRENT_CONFIG_REVISION`，并在 `infer_initial_lifecycle_with_gateway` 识别新 CLI 的 Live 配置与 DB `app_type`。
   - [src-tauri/src/installer/mod.rs](../src-tauri/src/installer/mod.rs)：将新组件纳入 `PIPELINE_ORDER`、并发巡检/预下载/安装/探针；老用户升级后 `reconcile_after_upgrade_inner` 会自动识别「已开通但尚未安装的新增 CLI」，在保留旧 CLI 零流量复用的同时引导一键补全，未授权账号则静默跳过。
8. **桌面前端与测试门禁（Vue + Tests）**
   - [src/assets/platforms/](../src/assets/platforms/)、[src/PlatformMark.vue](../src/PlatformMark.vue)、[src/setup.ts](../src/setup.ts)、[src/App.vue](../src/App.vue)：补充图标、类型与修复/反馈下拉项。
   - 补齐 `TempDir` 隔离的 Rust 单测、[tests/manifest.test.ts](../tests/manifest.test.ts)、[tests/real-device/blocks/](../tests/real-device/blocks/) 及 [tests/real-device/cases/](../tests/real-device/cases/) 脱敏回归 Case（严守 `alwaysRunOnRelease <= 10`、`liveSelected <= 3` 与零 PII 红线）。
