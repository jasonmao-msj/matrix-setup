# 项目协作约定

- 使用中文沟通和编写项目文档；代码标识符使用英文。
- 技术栈固定为 Tauri 2、Vue 3、TypeScript、Vite，使用 npm 管理依赖。
- 项目定位为 Token Matrix 全量离线极速桌面安装助手，目标平台为 **Windows（最高优先级）**、macOS、Linux。
- 核心架构原则：
  1. **选项 A 单文件全量离线包**：构建期按 `os-arch` 将 5 大官方原生制品（`CC Switch`、`Orca`、`Codex CLI`、`Claude Code`、`Antigravity CLI`）封装进安装包资源目录，安装期零公网二进制下载。
  2. **95% 确定性引擎优先**：常规安装、环境变量注入、CC Switch 供应商静默落盘（SQLite `cc-switch.db` + Live 配置同步）及三路并发探针验证，全部由 Rust 确定性状态机完成，全程无 AI 参与、无需用户点击导入确认弹窗。
  3. **5% Codex CLI 兜底自愈**：彻底弃用 Pi；仅在确定性引擎遭遇环境异常时，从离线 `payload/codex` 原地拉起无头隔离沙箱中的 Codex CLI 进行限时排障，并必须回交确定性验证器独立复验。
- 优先使用 Tauri 官方 API 和插件；系统权限按实际功能最小化配置。
- 前端修改运行 `npm run build`；Rust 修改运行 `cargo check --manifest-path src-tauri/Cargo.toml`。
- 按改动的影响范围选择测试，具体遵循 [测试规则](./TESTING.md)。
- 更新依赖时维护 `package-lock.json` 和 `src-tauri/Cargo.lock`，禁止提交 `node_modules`、`dist`、`target`、离线大体积 `payload` 或密钥。
