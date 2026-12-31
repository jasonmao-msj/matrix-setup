## 变更概要

<!-- 简述本次改动目标、核心实现与影响范围 -->

## 本地验证

- [ ] 前端/脚本：`npm run build`、`npm test`（含真机案例契约、积木隔离单测与公开仓 PII 门禁）
- [ ] Rust 改动（如涉及）：`cargo check --manifest-path src-tauri/Cargo.toml`、`cargo test --manifest-path src-tauri/Cargo.toml`

## 真机测试集与用户反馈防回归

- [ ] 若本次修复了真实用户线上异常/反馈：已在 `tests/real-device/cases/` 新增或加强对应防回归 Case（可用 `npm run test:draft-case` 起草脱敏草稿）
- [ ] 若新增/改名/删除了被 `watchPaths` 引用的源码文件：已同步更新受影响 Case 并通过 `npm test`
- [ ] 若为发版 PR：已运行 `npm run test:plan -- --since <上个版本tag> --platform windows|macos|linux` 核对本次真机必测清单（大版本按需追加 `--include-ai-live`）

## 公开仓库安全检查

- [ ] 确认本次提交（含 Case JSON、fixtures、测试与说明）不包含真实 `userId`、`userEmail`、`keyFingerprint`、原始 `setup.log`、API Key 或个人本机绝对路径
