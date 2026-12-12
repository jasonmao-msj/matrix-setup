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
   - 涉及 `#[cfg(windows)]` 分支（注册表 PATH、MSI 互斥锁、运行中 `.exe` 重命名替换）的改动，需确保非 Windows 开发机（macOS）可正常 `cargo check` 且在 GitHub Actions `windows-latest` 上通过编译与测试。
