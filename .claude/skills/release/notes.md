# 发布说明

`matrix-setup` 是**公开仓库**，GitHub Release 正文不仅给运维看，也可能被终端用户或下载站直接看到。`offline-bundle.yml` 在创建草稿 Release 时默认调用 `--generate-notes`（只会列出英文 PR 标题与链接），发版核对通过后，由拿着租约的会话整理成清晰、克制、零敏感信息的中文发布说明并更新到该 Release。

## 材料从哪来

- 上个版本 tag 到本次 tag 之间的所有合并 PR：`git log --first-parent --merges --oneline <上个tag>..vX.Y.Z`。
- 每个 PR 正文里的「用户可见的变化」与改动摘要。**别只信标题或摘要**：对着真实 diff 核一遍，确认功能确实存在且行为一致。
- 内置 5 大组件版本变化：`git diff <上个tag>..vX.Y.Z -- scripts/bundle-catalog.json` 以及本次 Release 里的 `release-manifest.json`（`bundledComponents`）。

## 写法

先一段面向用户的总述，再按章节分条，每条「名称：描述」，说清安装助手行为有什么变化、对用户有什么好处或操作提示。

- **总述**：一两句，概括本次版本最核心的改动，不写内部模块名或实现细节。
- **章节**：`## 新增功能`、`## 优化改进`、`## Bug 修复`，按需可加 `## 升级说明`（例如覆盖升级前需关闭旧窗口）与 `## 内置组件版本`（组件版本有变化或大版本时附上）。没有内容的章节整节删掉，不留空。
- **每条**：名称在前，冒号，写清用户能直接感知到的效果。纯内部改动（重构、单测、文档、CI）不写，除非影响用户安装或排查体验。
- **只写本次版本包含的改动**，用中文；保留末尾的 `Full Changelog` 对比链接便于追溯。

## 公开仓库绝对不能写进去的

`jasonmao-msj/matrix-setup` 对公网公开，以下内容**一条都不能出现**：

- 任何密钥、API Key、访问/管理令牌（含 `sk-` 及后台密钥）、COS/S3 桶名与凭据、Webhook URL/Secret、代码签名证书密码；
- 真实用户 `userId`、`userEmail`、`keyFingerprint`、原始 `setup.log`、用户报错截图或个人本机用户目录绝对路径（路径示例一律用 `~` / `$MANAGED_BIN_DIR` / `$APP_LOG_FILE` 占位）；
- 内部服务器 IP、主机名、后台管理地址、未公开内部接口、定价策略、上游供应商名或风控策略细节；
- 未经核实的绝对承诺（“彻底解决”“绝不再出现”）；diff 里没有对应修复不写“修复”。

## 示例

```markdown
本次版本优化安装验收的免扣窗口策略，并修复 Windows 下复用到 npm 脚本 CLI 时的校验冲突与 Codex 探针受本机历史插件干扰的问题。

## 优化改进

- 安装免扣窗口按需开启与自动续期：将免扣校验窗口延迟至完成组件下载、进入模型探针前再开启，并在自动排障期间按需续期，避免慢下载或长耗时排障导致窗口提前过期；无免扣窗口时仅探测轻量主力模型以降低开销。
- 手动 AI 修复计费提示：使用常驻「AI 修复」功能前在界面中明确提示实际模型调用计费说明。

## Bug 修复

- 修复 Windows 复用全局 npm 版 `claude.cmd` 时，后续验收仍强查原生二进制路径并误报给 Codex CLI 触发不必要自愈的问题。
- 修复 Codex 探针未隔离本机既有配置与插件导致超时误触发长时间自愈的问题，并补充超时重试。
- 修复上游通道瞬时异常被误判为本地安装损坏从而触发无效本地修复的问题。

**Full Changelog**: https://github.com/jasonmao-msj/matrix-setup/compare/v0.5.3...v0.5.4
```

## 怎么更新到 GitHub Release

`offline-bundle.yml` 完成原子转正后，在本地写好临时文件，自查无 PII/密钥，再一次性更新（编辑 Release 说明**不会**重新触发打包流水线，也**不会**重发 Webhook）：

```bash
TAG="vX.Y.Z"
R="jasonmao-msj/matrix-setup"
D="$(mktemp -d)"

# 将写好的中文发布说明写入 $D/notes.md，先自查是否误含敏感词/本机路径
grep -nE 'sk-|Bearer |/Users/|C:\\Users\\|[0-9]{1,3}(\.[0-9]{1,3}){3}|myqcloud|webhook|/admin/' "$D/notes.md" && \
  echo "⚠ 检测到疑似敏感信息，请人工核对后再更新" || true

gh release edit "$TAG" --repo "$R" --notes-file "$D/notes.md"
rm -rf "$D"
```

更新完可用 `gh release view "$TAG" --repo "$R"` 确认最终展示效果。
