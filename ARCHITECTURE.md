# Token Matrix Setup 架构设计蓝图

## 1. 设计目标与 SLA

- **核心指标**：用户从打开安装包到全套工作台与授权 Agent 就绪，总耗时 **< 5 分钟**（不含安装包下载时间）：
  - **正常路径（≥ 95% 用户）**：纯确定性并发离线安装 + 静默配置 + 三路并发探针，目标耗时 **40 ~ 90 秒**。
  - **异常自愈路径（< 5% 用户）**：确定性引擎快速识别阻塞 → 原地唤醒离线内置 `Codex CLI` 靶向排障（限时 90 秒） → 确定性复验通过，目标总耗时 **2.5 ~ 3.5 分钟**。
- **平台优先级**：**Windows（x64 / arm64）为第一保障平台**；同时在 macOS（Apple Silicon / Intel，也是主力开发机）与 Linux（x64 / arm64）保持完整跨平台架构一致性。

---

## 2. 分层架构

```text
Layer 0: 构建期离线打包层 (scripts/prepare-bundle.mjs)
  └─ 按 target (win/mac/linux × x64/arm64) 拉取并校验 SHA-256，生成单文件安装包内嵌资源
       ├─ bundle-manifest.json
       └─ payload/{codex, claude, agy, ccswitch, orca} (全原生制品，零 Node.js/npm 运行时依赖)

Layer 1: 桌面宿主与安全凭据层 (Tauri 2 + Credential Store + Deep Link)
  └─ tokenmatrix://connect?key=... 单实例唤起，密钥存入 Windows Credential Manager / macOS Keychain

Layer 2: 95% 确定性安装内核 (src-tauri/src/installer/)
  ├─ preflight.rs : OS/Arch 校验、磁盘空间、受管目录可写性、进程互斥检查
  ├─ cli.rs       : Codex / Claude / Agy 并行落盘（含 Windows 运行中 .exe 重命名热替换）
  ├─ desktop.rs   : Windows MSI (1618 锁轮询) & NSIS 静默安装 / macOS .app.tar.zst 解包去隔离 / Linux AppImage
  ├─ env.rs       : Windows HKCU\Environment (保留 REG_EXPAND_SZ) + WM_SETTINGCHANGE 广播；Unix Shell PATH
  ├─ ccswitch.rs  : 零弹窗静默配置落盘（同步写入 ~/.cc-switch/cc-switch.db 与三大客户端 Live 配置）
  └─ verify.rs    : 落盘哈希/版本校验 + tokio::join! 三路并发真实客户端连接探针

Layer 3: 5% Codex CLI 兜底自愈层 (src-tauri/src/doctor/)
  └─ 确定性步骤失败 → 生成结构化 FaultContext → 隔离 CODEX_HOME 原地调用 payload/codex exec --json
     → 仅利用本地离线制品解除环境阻塞（严禁公网重下二进制）→ 回炉 installer::verify 独立复验
```

---

## 3. 核心工程决策细则

### 3.1 选项 A：单文件全量离线安装包

下载前由官网识别 `OS + CPU 架构`，向用户交付单个自包含安装包：
- **Windows（首要保障）**：NSIS 单文件 `.exe` 安装器/引导器，内嵌全部离线 `payload/`，彻底规避用户在 `.zip` 预览窗口直接双击导致丢失同级目录文件、以及 PowerShell `ExecutionPolicy` 拦截脚本的问题。
- **macOS**：单文件 `.dmg`（内含整包 ad-hoc 或 Developer ID 签名的 `Token Matrix.app`，离线制品置于 `Contents/Resources/bundle/payload/`）。CI 阶段预先将 `CC Switch.dmg` 与 `Orca.dmg` 提取压缩为 `.app.tar.zst`，避免用户机 `hdiutil attach` 卡死，并在落盘时由 Rust 直接剥离 `com.apple.quarantine` 属性，实现全程零二次安全弹窗。
- **Linux**：单文件 `.deb`（Codex 采用 `musl` 静态链接二进制，AppImage 在无 `libfuse2` 环境下自动 `--appimage-extract` 解包运行）。

### 3.2 Windows 优先专项加固

1. **运行中 `.exe` 免杀进程热替换**：当目标位置存在正在运行的旧版 `codex.exe` / `claude.exe` / `agy.exe` 导致覆写报 `ERROR_SHARING_VIOLATION` 时，利用 NTFS 允许重命名活动可执行文件的特性，将其移为 `<name>.old.<timestamp>.exe`（下次启动清理），再将新版原子移入原位。
2. **Windows Installer `1618` 互斥锁等待**：安装 `CC Switch.msi` 前探测系统 `Global\_MSIExecute` 互斥体；若遇系统后台更新占用，按指数退避轮询等待（最长 45 秒），避免直接抛出 1618 失败。
3. **注册表 `PATH` 类型安全**：修改 `HKCU\Environment\Path` 时严格保留 `REG_EXPAND_SZ` 类型（绝不降级为 `REG_SZ`），去重置顶 `%LOCALAPPDATA%\TokenMatrix\bin` 后广播 `WM_SETTINGCHANGE`。
4. **真实用户主目录定位**：与上游 CC Switch 保持一致，在 Windows 上通过 `FOLDERID_Profile`（`dirs::home_dir()`）定位用户主目录，不受 Git Bash / MSYS 注入的 `HOME` 环境变量干扰。

### 3.3 CC Switch 零弹窗静默种子落盘机制

上游 `ccswitch://v1/import` 协议出于防网页诱导考虑强制要求前端弹窗确认，且单槽位队列不支持并发导入。本安装器作为拥有本地系统权限的受信任安装程序，采用**双写原子同步**实现零弹窗静默激活：

1. **状态检测与原配置保护**：
   - 检查 `~/.cc-switch/cc-switch.db`（Schema v31+，`providers` 与 `provider_endpoints` 表）以及三大客户端的 Live 配置（`~/.claude/settings.json`、`~/.codex/config.toml` + `auth.json`、`~/.gemini/config/config.json`）。
   - 若 CC Switch 正在运行，先协调安全连接或提醒关闭，并检测是否存在本地代理接管占位符（`PROXY_MANAGED`）。
   - 首次接管前将用户原有的非空 Live 配置备份至本机安全备份目录及 CC Switch 供应商表（保留原记录，仅将原记录 `is_current` 置为 `0`），确保用户随时可在 CC Switch 内一键切回原供应商。
2. **SQLite 供应商表幂等 Upsert**：
   - 在 `~/.cc-switch/cc-switch.db` 的单个 `SAVEPOINT` 事务中，为已授权的 `claude`、`codex`、`agy` 写入 `Token Matrix` 供应商记录（`is_current = 1`）及对应网关地址（Codex 为 `https://token-matrix.com/v1`，Claude / Agy 为 `https://token-matrix.com`）。
3. **客户端 Live 配置原子落盘**：
   - 同步以临时文件 + `fsync` + `rename` 原子更新三大客户端的 Live 配置文件，使 CLI、Orca 与 CC Switch UI 状态在安装完成瞬间 100% 一致，紧接着直接进入三路并发探针验收。

### 3.4 Codex CLI 5% 兜底自愈协议

- **原地免安装启动**：直接调用安装包内置的 `payload/codex/codex(.exe)`，即使前序受管目录写入失败也能正常运行。
- **配置完全隔离**：每次排障创建一次性临时目录作为 `CODEX_HOME`，动态生成指向 `https://token-matrix.com/v1` 的最小 `config.toml`，绝不污染用户真实的 `~/.codex`。
- **结构化上下文移交**：向 `codex exec --json` 提供 `FaultContext`（含失败组件、阶段、退出码、尾部 stderr、本地离线制品绝对路径与 SHA-256、环境快照）。
- **零信任复验**：限时 90 秒；Codex 退出后必须重新执行 `installer::verify` 进行硬核哈希、版本与连通性校验，绝不采信模型口头报告的“已成功”。
