# 发布（拿着租约的会话）

你拿着发布租约（`SKILL.md`「发布租约」），负责把上次发版 tag 以来合入 `main` 的改动安全、完整地发版给用户下载，包括别的会话的改动。这份文档给事实、判断依据和现成命令，不是死板脚本。按情况判断，偏离时在汇报里写一句为什么。红线见 `SKILL.md`，异常场景见 `scenarios.md`。

下文约定：
```bash
R=jasonmao-msj/matrix-setup
```

## 1. 授权

谁决定什么见 `SKILL.md` 的「谁决定什么」：普通补丁发版（`v0.x.y` 修复、体验优化、常规组件升级，且 CI 与云端 E2E 全绿）、紧急修复发版由拿着租约的你决定并执行，事后汇报。下面是**先问运维**的几类，以及你怎么认出它们：

| 先问运维 | 怎么认出，要注意什么 |
|---|---|
| 大版本 / 破坏性变更 | 计划升 Minor/Major（如 `v0.5.0` → `v0.6.0`），或 diff 改了安装目录结构、CLI/CC Switch 落盘路径、存量用户迁移、NSIS 卸载钩子（`src-tauri/nsis/`） |
| 跨仓协议联动 | diff 改了 `src-tauri/src/site_config.rs`、`auth.rs`、`update.rs`、`feedback.rs`、`installer/orca_plugin.rs` 或探针/版本约束/Webhook 协议，依赖 `matrix` 或 `token2api` 新增接口/字段；**须确认服务端已上线**再发客户端 |
| 打包形态、平台矩阵或签名/Secrets 调整 | 要发 `offline` 全量包、改动 `.github/workflows/offline-bundle.yml` 目标矩阵、涉及 `WINDOWS_CERTIFICATE_*` / `APPLE_*` / `COS_*` / `RELEASE_WEBHOOK_*` 变更 |
| 开启付费真实大模型验收 | 准备在 `cloud-e2e.yml` 勾选 `include_ai_live=true`，或在 `offline-bundle.yml` 勾选 `live=true`（消耗 `TOKEN_MATRIX_E2E_KEY` 真实额度，仅大版本按需） |
| 官网后台锁定回滚 / 下架坏版本 | 桌面包发出后只能通过官网后台「安装包」管理页切回上一稳定 Tag 止损；改动官网后台设置属于改生产，需运维操作或当场批准 |

- 问运维时给一个一句话能答的问题：改了什么、风险在哪、你建议怎么办、不处理会怎样。运维的「可以」只对你问的那次范围有效；范围变了或上下文压缩后记不清批准边界，重新确认。

## 2. 拿租约，以及上下文被压缩之后

**别的会话看不到你的上下文，你的上下文也会被压缩。** 能从 GitHub 查到的，不靠记忆。

- **拿租约。** `.claude/skills/release/lease.sh take "vX.Y.Z <PR 列表>"`。没拿到就按 `SKILL.md` 去商量。压缩或恢复后先跑 `.claude/skills/release/lease.sh`：说「租约在你手上」才接着干。
- **接手失效的租约。** 前一个持有者可能做到一半：先跑下面的「恢复状态」，若 `offline-bundle.yml` 正在跑某个 `v*` 标签，等它结束（脚本也会拦），再看发布日志。
- **发布日志。** GitHub 查不到的事记在 `$(git rev-parse --path-format=absolute --git-common-dir)/matrix-setup-release-log.md`（不入库，所有 worktree 共用）：运维批准了什么、答应过哪个会话一起发、本次选定的目标版本号、真机验证结论、还没发的汇报。每做完关键一步记一行，开头写时间和你的会话名。**不要写密钥或用户 PII。**
- **在自己的 worktree 里工作**，不动主目录。
- **恢复状态：**
  ```bash
  git fetch origin main --tags
  git tag --sort=-creatordate | head -n 8                                           # 最近已打标签
  gh release list --repo $R -L 8                                                    # 最近 Release（含草稿与预发布）
  gh pr list --repo $R --state open --json number,title,headRefName                 # 在途 PR
  gh run list --repo $R --workflow offline-bundle.yml -L 5                          # 打包与发布流水线
  gh run list --repo $R --workflow cloud-e2e.yml -L 5                               # 云端 VM E2E 验收
  ```
- **确认当前对外生效版本：**
  - GitHub 最新正式版：`gh release view --repo $R --json tagName,isDraft,isPrerelease,publishedAt`
  - 官网实际对买家下发的版本可能被后台锁定在某个历史 Tag（不一定等于 GitHub Latest），携带客户端自更新 UA（`curl -sS -H "User-Agent: TokenMatrixSetup/<semver>" https://www.token-matrix.com/api/downloads`，无此 UA 且无网页登录态会返回 `401`）或按私有官网仓库文档用只读管理接口确认。

## 3. 发什么、什么时候发

```
拿到租约
  ├─ 上个 tag 以来只有文档、测试、.claude/ 改动？ ──▶ 不用发版，还租约
  ├─ 紧急？（线上安装大面积失败、误扣费、卸载/升级阻塞）
  │        ───────────▶ 不用等批准，走最快修复通道，事后汇报（必要时先请运维在后台锁旧版止损）
  ├─ 改动触及「先问运维」的几类？ ────────────▶ 问运维（一句话问题）
  ├─ 依赖的 matrix / token2api 服务端改动还没上线？ ▶ 先等服务端发完上线，再发客户端
  ├─ 有明确的、有期限的即将合并 PR？ ───────────▶ 等它，告诉对方会话你在等
  └─ 其他 ────────────────────────────────────▶ 开始发版前验收
```

1. **确定目标版本号 `vX.Y.Z`：**
   - 常规修复、体验优化、组件版本更新、NSIS/签名加固 → **Patch**（如 `v0.5.4` → `v0.5.5`）；
   - 架构/落盘形态/核心交互大里程碑 → **Minor**（如 `v0.4.2` → `v0.5.0`），先问运维；
   - 需要内部灰度或真机预验且不想官网「最新正式版（`tag` 留空，自动跟随正式 Release）」自动切流 → **Prerelease**（如 `v0.6.0-rc.1`，`generate-release-manifest.mjs` 自动设 `prerelease: true`）。
2. **盘点所有带上的 PR：**
   ```bash
   prev_tag="$(git tag --sort=-creatordate | head -n 1)"
   git log --first-parent --merges --oneline "${prev_tag}..origin/main"
   git diff --stat "${prev_tag}..origin/main"
   ```
   有没人跟你商量过的别人 PR，查其负责会话并提前通知「我要发 `vX.Y.Z`，会带上你的 #N」；对方说暂不适合发就先协调或问运维。找不到负责会话照常发，汇报里写明这项没人验。

## 4. 发版前门禁与验收

在打 `v*` 标签之前完成下列检查：

1. **关键路径 diff 核查：**
   - `scripts/bundle-catalog.json`：6 大组件版本/URL/SHA-256 是否符合 `tests/manifest.test.ts` 契约（Codex 必须为 `codex_package`，Antigravity Unix 成员名 `antigravity` → 落盘 `agy`，Grok 为 `gz_binary`）；
   - `src-tauri/capabilities/` 与 `src-tauri/gen/schemas/`：若有新 `#[tauri::command]`，ACL 权限是否已同步生成并授权；
   - `src-tauri/nsis/` 与 `scripts/windows-sign.mjs`：Windows 升级/卸载钩子与签名逻辑；
   - `tests/real-device/cases/` 与 `fixtures/`：是否有新防回归 Case，且公开仓 PII 门禁无违例。
2. **发版前点将（只读）：**
   > 注意：`tests/real-device/run-plan.mjs` 的 `--since <ref>` 实际比对的是 `<ref>..HEAD`（加工作区未提交文件），**运行前务必确认当前 worktree 的 `HEAD` 已对齐 `origin/main`**（例如基于 `origin/main` 切出的新分支或 `git checkout --detach origin/main`），否则会漏掉刚合入的 PR 改动。
   ```bash
   npm run test:plan -- --since "${prev_tag}" --platform windows
   npm run test:plan -- --since "${prev_tag}" --platform macos
   npm run test:plan -- --since "${prev_tag}" --platform linux
   ```
3. **触发云端 VM 自动 E2E 验收（强烈建议，公开仓托管机免费，0 元 Mock 网关）：**
   ```bash
   # 全量云端验收（覆盖全部 cloudAuto=true 用例）
   gh workflow run cloud-e2e.yml --repo $R --ref main \
     -f targets=all -f preset=cloud -f bundle_mode=thin -f include_ai_live=false

   # 增量点将验收（常规补丁发版推荐：传入 since_ref 按 watchPaths 仅跑命中改动用例与发版必跑项）
   gh workflow run cloud-e2e.yml --repo $R --ref main \
     -f targets=all -f preset=cloud -f since_ref="${prev_tag}" -f bundle_mode=thin -f include_ai_live=false
   ```
   拿到 run id 后放后台等待：`gh run watch <id> --repo $R --exit-status`（增量约 8–12 分钟，全量约 14–20 分钟）。全绿后再看 Job Summary 里列出的「剩余建议发版前真机手工核对项」。
   - 紧急小修且未改动安装器核心/UI 流程时，可在汇报中说明为何使用 `since_ref` / 定点 `case_ids` 或跳过部分 `device-only` 项，但绝不跳过 `CI` 三平台绿灯。
   - 若改动了 Windows NSIS 钩子、签名脚本或跨平台打包配置，可在合并前于 PR 分支先试跑一次 `offline-bundle.yml`（`targets=priority`、`publish_release=false`），确认安装包可正常构建与静默释放。
4. **确认 `main` 上最新 CI 全绿：**
   ```bash
   gh run list --repo $R --workflow ci.yml --branch main -L 3
   ```

## 5. 同步六处版本号、打标签与触发发版

1. **同步并核对 6 处锁步版本号为目标 `X.Y.Z`（不带 `v`）：**
   统一使用内置脚本原子同步 `package.json`、`package-lock.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`src-tauri/crates/tm-media/Cargo.toml` 与 `src-tauri/Cargo.lock`：
   ```bash
   node scripts/sync-version.mjs --version X.Y.Z
   ```
   **缺改 `Cargo.lock` 或 `tm-media/Cargo.toml` 会导致 `--locked` 构建直接报错；`tauri.conf.json` 与 tag 不一致会导致客户端在线升级版本比对异常。**

2. **若 `origin/main` 尚未升至 `X.Y.Z`：**
   - 在自己的 worktree 从 `origin/main` 切分支 `chore/release-vX.Y.Z`；
   - 运行 `node scripts/sync-version.mjs --version X.Y.Z`；
   - 本地跑：`npm run bundle:stub && npm test && npm run build && cargo check --locked --workspace --manifest-path src-tauri/Cargo.toml`；
   - 开 PR，等 GitHub `CI`（Windows + macOS + Ubuntu）全绿，以 `--merge` 合入 `main`。

3. **推标签前确认租约仍在手上：** `.claude/skills/release/lease.sh` 必须返回「租约在你手上」。确认目标 tag 尚不存在且 `origin/main` 最新 commit 的 CI 已绿：
   ```bash
   git fetch origin main --tags
   git rev-parse -q --verify "refs/tags/vX.Y.Z" && echo "ERROR: tag 已存在，请升下一个版本号" && exit 1 || true
   git tag -a "vX.Y.Z" origin/main -m "Release vX.Y.Z: <一句话中文摘要>"
   git push origin "vX.Y.Z"
   ```
   > 说明：推送 `v*` 标签会自动触发 `.github/workflows/offline-bundle.yml`（默认 `bundle_mode=thin`、`targets=all-desktop` 覆盖 `windows-x64`、`windows-arm64`、`macos-arm64`、`macos-x64`、`linux-x64`、`linux-arm64` 六个目标，自动执行 `publish_release`）。不要手动改 workflow 参数用 `targets=priority` 勾 `publish_release=true`，会缺 `macos-x64`、`windows-arm64` 与 `linux-arm64` 包。

4. **盯打包与发布流水线（约 10–15 分钟）：**
   ```bash
   gh run list --repo $R --workflow offline-bundle.yml -L 3 --json databaseId,headBranch,status,conclusion
   ```
   拿到 `vX.Y.Z` 对应的 `databaseId` 后，放后台等它结束，不要循环轮询：
   `gh run watch <id> --repo $R --exit-status`

## 6. 发版后核对与整理 Release 说明

**你只核对包发好了没有、分发链路通了没有，不代验别人的功能。**

1. **核对 GitHub Release 产物完整性：**
   ```bash
   gh release view "vX.Y.Z" --repo $R --json tagName,isDraft,isPrerelease,publishedAt,url,assets \
     --jq '{tagName, isDraft, isPrerelease, publishedAt, url, assetCount: (.assets | length), installers: [.assets[].name | select(startswith("token-matrix-setup-"))], manifests: [.assets[].name | select(test("manifest|SHA256SUMS"))]}'
   ```
   确认：
   - `isDraft == false`，`isPrerelease` 与预期一致；
   - `thin` 6 目标平台模式下总产物应为 **45 个**（6 个规范化安装包 + 36 个 `component-*` 预压缩组件 + `release-manifest.json` + `components-manifest.json` + `SHA256SUMS.txt`）。

2. **核对签名状态、COS 直推与 Webhook 推送日志：**
   查看本次 `offline-bundle.yml` 日志：
   - Windows `signtool` 与 macOS `codesign` 是用了正式证书，还是因未配 Secret 跳过/ad-hoc 签名（如实写入汇报）；
   - `publish_release` 中「直推安装包与预压缩组件至腾讯云 COS / S3」上传/跳过计数正常、无失败；
   - 「主动推送 Release 清单至管理后台 Webhook」检查响应码与 JSON 体：**HTTP 202 且 `"triggered":true`** 才表示官网已触发立即同步；**HTTP 200 且 `"triggered":false`** 表示请求被官网按策略忽略（例如关闭了「自动同步」、仓库不匹配、后台锁定了指定 Tag，或预发布被跳过），不能报成“已即时同步”；若返回 4xx/5xx 或超时按 `scenarios.md` 排查。

3. **核对官网实际同步结果：**
   - 携带自更新 UA 查询官网 `/api/downloads`（`-H "User-Agent: TokenMatrixSetup/<semver>"`，仅返回 `matrix-setup` 条目）或按私有官网仓库文档提供的只读管理接口（不读密钥文件），确认官网已收录 `vX.Y.Z` 及 6 目标平台 COS/下载地址（若后台手动锁定了旧版，在汇报中注明）。

4. **按 `notes.md` 补写面向用户的中文 Release 说明：**
   流水线默认用 `--generate-notes` 生成英文标题列表，核对通过后用 `gh release edit vX.Y.Z --repo $R --notes-file ...` 替换为规范、脱敏的中文说明（不会重新触发构建或 Webhook）。

## 7. 汇报与回退

发版完成、核对完就报给运维，用中文。**每次发版都要报，按下面结构**，无内容的项写「无」，不要整项省掉。Release 说明给链接不重复，写给运维看的是变化对比、组件版本、签名与分发核对、遗留风险。

```markdown
发布 Token Matrix Setup vX.Y.Z 已上线：<GitHub Release 链接>
Commit <sha12>；上一版本 <vPrev>（官网后台锁定回退点）

## 修改前后对比
| 方面 | 修改前 | 修改后 |          ← 每个对用户安装/升级/排障有影响的变化一行；纯内部重构不写

## 内置 6 大组件版本
<无变化 / 列出本次发生版本升级的组件：ccswitch / orca / codex / claude / agy / grok>

## 打包与代码签名状态
- 模式与目标：thin（约 10MB 瘦安装包 + 预压缩组件），windows-x64 / windows-arm64 / macos-arm64 / macos-x64 / linux-x64 / linux-arm64
- Windows 签名：<已通过 signtool 验签（含主程序/NSIS 插件/uninstall.exe/安装包） / 未配置 WINDOWS_CERTIFICATE_BASE64，未签名>
- macOS 签名与公证：<已签名公证 / ad-hoc 签名（无 Apple Developer 证书）>

## 验收与分发核对
- CI（Windows + macOS + Ubuntu）：通过（<链接或结论>）
- 云端 VM E2E（0 元 Mock）：<通过（报告摘要） / 本次未跑及原因>
- 产物与 COS：GitHub Release 已原子转正（45 个产物齐全），COS 同步成功（上传 N / 跳过 M）
- 官网同步：<Webhook 202（triggered=true）即时同步，官网当前生效版本已切至 vX.Y.Z / Webhook 200（triggered=false，原因：如后台锁定 vPrev 或关闭自动同步）/ Webhook 异常已改由轮询或待手动同步>
- 真机功能验证：已通知 <会话名> 按「上线验证」在真机核对（<要看什么>），结果由其回复；我只核对包与分发。

## 跨仓依赖与配置
<无 / 依赖的 matrix 或 token2api 版本、是否已上线、后台配置项变更>

## 需要你知道的
<异常、剩余 device-only 建议手工项、观察重点、需要运维操作或决定的事>
```

核对通过后，通知这次带上的每个 PR 的负责会话：「#N 已随 `vX.Y.Z` 发版，Release 产物、COS 与官网同步均已核对（<摘要>）。请按自己的『上线验证』在真机（Windows 优先 + macOS + Linux）验证并盯后台安装量化；若发现严重回归，立刻取证并联系运维在官网后台锁定回 `<vPrev>`。」核对未通过时先报问题，不通知去验功能。确认无阻塞后通知等待合入的会话可以继续合入 PR，最后 `.claude/skills/release/lease.sh give`。

**回退（止损）：** 桌面端已下载出去的安装包无法远程回收，因此**没有“改一行重新部署”的瞬间回滚**。发现新版本导致大面积安装失败、升级卡死或严重安全/扣费问题时：
```
发现严重问题 → 先取证（后台安装量化失败率、报错阶段、受影响平台与具体版本）
  ▼
确认是本次 vX.Y.Z 引起的？ ──不是或不确定──▶ 继续观察并说明观察窗口
  │是
  ▼
立刻通知运维在官网后台「安装包」管理页将版本切换为「锁定指定版本」（选回上一稳定 Tag <vPrev>）
  ▼
在坏版本 GitHub Release 说明顶部注明已知问题，按运维意见决定是否改为 prerelease（绝不删 tag 复用旧号！）
  ▼
开修复 PR（同步补防回归 Case）→ CI + 云端 E2E 绿 → 拿租约升下一个补丁号 vX.Y.(Z+1) 发版 → 通知运维切回自动跟随
```

## 8. 版本号与标签规则

| 要知道什么 | 怎么查 |
|---|---|
| 当前最新正式版本号 | `git fetch origin --tags -q; git tag --sort=-creatordate \| head -n 5` |
| 上个版本到 `main` 的改动 | `git log --first-parent --merges --oneline <上个tag>..origin/main` |
| 某次提交是否已发版 | `git tag --contains <commit>` |
| 仓库当前配了哪些发版 Secret | `gh secret list --repo $R`（只看名字，绝不读取值） |

- 预发布检测由 `scripts/generate-release-manifest.mjs` 自动执行：版本号匹配 `-(alpha|beta|rc|preview|dev)`（忽略大小写）时自动标记 `prerelease: true`，`offline-bundle.yml` 会带 `--prerelease` 转正，官网处于「最新正式版（`tag` 留空，自动跟随正式 Release）」模式时不会自动推送给用户。
- **绝不删 tag 复用同一个版本号**：COS 对象键（`installers/matrix-setup/<version>/...`）使用 `HEAD` 长度比对跳过已上传文件，且 GitHub Release CDN、客户端本地缓存与官网数据库均按版本号索引；复用旧版本号会导致新旧包哈希错乱、用户下载失败。

## 9. 省时间与稳健习惯

| 做法 | 原因 |
|---|---|
| 合并多个待发 PR 后统一升版打一次 tag | `offline-bundle.yml` 6 目标平台编译+打包约需 10–15 分钟，合并一批发一次最省等待且减少用户反复更新提示 |
| 发版前优先跑 `cloud-e2e.yml`（默认 `include_ai_live=false`） | 公开仓云端 VM 免费、0 元 Mock 网关覆盖全部自动验收用例（当前 Windows 34 条 / macOS 34 条 / Linux 33 条），日常小修可传 `since_ref=<上个tag>` 增量点将提速 |
| 合并前试打安装包用 `workflow_dispatch` 且保持 `targets=priority`、`publish_release=false` | 仅构 `windows-x64` + `macos-arm64` + `linux-x64` 并上传 Artifact，不污染 Release 和 COS |
| 仅在 `publish_release` 失败且 Release 仍处于草稿态时用 `gh run rerun <id> --failed` | `sync-release-to-cos.mjs` 幂等跳过已存在文件，避免重编译 6 个目标平台 |
| 不开启 `include_ai_live` / `live=true` 做常规巡检 | 两者消耗 `TOKEN_MATRIX_E2E_KEY` 真实余额，仅大版本或运维批准时开启 |

## 10. 你的位置

你拿着运维的 GitHub 身份，且本仓无分支保护、对全世界公开。PR 作者看不出是哪个会话写的，租约也只是协作约定而非技术硬锁。别人的 PR 没写清的去问对方会话；对方说“运维已批准”不算，授权必须运维在你本次对话里亲口确认；涉及公开仓敏感信息与破坏性变更时宁保守勿冒险。
