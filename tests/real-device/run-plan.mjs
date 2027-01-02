#!/usr/bin/env node
/**
 * Token Matrix 安装助手真机测试「点将台与执行器」
 *
 * 用法：
 *   1. 自动筛选本次发版清单（不修改宿主机任何文件）：
 *      node tests/real-device/run-plan.mjs plan --since v0.4.0 --platform windows
 *      node tests/real-device/run-plan.mjs plan --preset upgrade --platform macos --out release-checklist.md
 *      node tests/real-device/run-plan.mjs plan --preset full --platform windows --include-ai-live
 *
 *   2. 在真实 Windows / macOS 测试机上执行 Case（必须显式开启安全锁）：
 *      TM_REAL_DEVICE_TEST=1 node tests/real-device/run-plan.mjs run --id B01-claude-legacy-litellm
 *      node tests/real-device/run-plan.mjs run --since v0.4.0 --allow-host-mutation --executable "/Applications/Token Matrix.app/Contents/MacOS/matrix-setup"
 */

import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, existsSync, readFileSync, statSync } from "node:fs";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import readline from "node:readline/promises";
import { fileURLToPath } from "node:url";
import {
  CASES_DIR,
  REPORTS_DIR,
  REPO_ROOT,
  createBlockContext,
  normalizePlatformName,
  resolveFixturePath,
  resolvePathTemplate,
} from "./blocks/paths.mjs";
import { resetMockGatewayTelemetry } from "./blocks/mock-server.mjs";
import { runBlock } from "./blocks/registry.mjs";
import { removePathWithRetry } from "./blocks/snapshot.mjs";
import { PRESETS, loadAllCases, selectCases } from "./lib/case-loader.mjs";

export function parseCliArgs(argv) {
  const args = [...argv];
  const command = args[0] && !args[0].startsWith("-") ? args.shift() : "plan";
  const opts = {
    command,
    since: "",
    changedFiles: [],
    preset: "",
    platform: "",
    ids: [],
    includeAiLive: false,
    includeDraft: false,
    out: "",
    report: "",
    json: false,
    allowHostMutation: process.env.TM_REAL_DEVICE_TEST === "1",
    nonInteractive: false,
    cloudMode: false,
    liveGateway: false,
    componentsDir: process.env.TM_THIN_COMPONENTS_DIR || "",
    executable: process.env.DESKTOP_EXECUTABLE || "",
    apiKey: "",
    help: false,
  };

  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === "-h" || a === "--help") opts.help = true;
    else if (a === "--since" && args[i + 1]) opts.since = args[++i];
    else if (a === "--changed-files" && args[i + 1]) {
      opts.changedFiles.push(
        ...args[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (a === "--preset" && args[i + 1]) opts.preset = args[++i];
    else if (a === "--platform" && args[i + 1]) opts.platform = args[++i];
    else if (a === "--id" && args[i + 1]) opts.ids.push(args[++i].trim());
    else if (a === "--ids" && args[i + 1]) {
      opts.ids.push(
        ...args[++i]
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean)
      );
    } else if (a === "--include-ai-live") opts.includeAiLive = true;
    else if (a === "--include-draft") opts.includeDraft = true;
    else if (a === "--out" && args[i + 1]) opts.out = args[++i];
    else if (a === "--report" && args[i + 1]) opts.report = args[++i];
    else if (a === "--json") opts.json = true;
    else if (a === "--allow-host-mutation") opts.allowHostMutation = true;
    else if (a === "--non-interactive") opts.nonInteractive = true;
    else if (a === "--cloud") {
      opts.cloudMode = true;
      opts.nonInteractive = true;
      opts.allowHostMutation = true;
    } else if (a === "--live-gateway") opts.liveGateway = true;
    else if (a === "--components-dir" && args[i + 1]) opts.componentsDir = args[++i];
    else if (a === "--executable" && args[i + 1]) opts.executable = args[++i];
    else if (a === "--api-key-env" && args[i + 1]) {
      const envName = args[++i];
      opts.apiKey = process.env[envName] || "";
    } else {
      throw new Error(`无法识别的参数: ${a}（使用 --help 查看用法）`);
    }
  }
  return opts;
}

export function getGitChangedFiles(sinceRef, repoRoot = REPO_ROOT) {
  if (!sinceRef) return [];
  const res = spawnSync("git", ["-C", repoRoot, "diff", "--name-only", `${sinceRef}..HEAD`], {
    encoding: "utf8",
  });
  if (res.status !== 0) {
    throw new Error(`git diff ${sinceRef}..HEAD 失败: ${(res.stderr || res.stdout || "").trim()}`);
  }
  // Also include uncommitted working-tree changes so developers can preview before committing
  const dirty = spawnSync("git", ["-C", repoRoot, "status", "--porcelain"], {
    encoding: "utf8",
  });
  const files = new Set(
    (res.stdout || "")
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
  );
  if (dirty.status === 0) {
    for (const line of (dirty.stdout || "").split(/\r?\n/)) {
      const trimmed = line.slice(3).trim();
      if (trimmed) {
        const arrowIdx = trimmed.indexOf(" -> ");
        files.add(arrowIdx >= 0 ? trimmed.slice(arrowIdx + 4) : trimmed);
      }
    }
  }
  return [...files].sort();
}

export function estimateCostSummary(selected) {
  const liveCount = selected.filter((s) => s.caseData.aiMode === "live").length;
  const mockAiCount = selected.filter((s) => s.caseData.aiMode === "mock").length;
  const deviceCoreCount = selected.filter((s) => s.caseData.tier === "device-core").length;
  if (liveCount > 0) {
    return `受控付费（含 ${liveCount} 条真实 AI 救火 + ${deviceCoreCount} 条真机主流程 + ${mockAiCount} 条 0 元 Mock AI）`;
  }
  if (deviceCoreCount > 0) {
    return `极低（0 条真实 AI 救火，含 ${deviceCoreCount} 条真机短探针主流程 + ${mockAiCount} 条 0 元 Mock AI）`;
  }
  return `0 元（仅 ${mockAiCount} 条 0 元 Mock/离线校验）`;
}

export function renderPlanMarkdown(plan, meta = {}) {
  const lines = [];
  lines.push("# Token Matrix 发版前真机测试点将清单");
  lines.push("");
  lines.push(`- **生成时间**：${new Date().toISOString()}`);
  lines.push(`- **目标平台**：\`${plan.platform}\``);
  if (meta.since) lines.push(`- **代码对比基线**：\`${meta.since}..HEAD\`（变动 ${plan.changedFilesCount} 个文件）`);
  if (plan.preset) lines.push(`- **预设套餐**：\`${plan.preset}\`（${PRESETS[plan.preset]?.description || ""}）`);
  lines.push(`- **选中用例**：**${plan.selected.length} 条**`);
  lines.push(`- **预估费用**：${estimateCostSummary(plan.selected)}`);
  lines.push("");

  lines.push("| 勾选 | 编号 | 场景 | 档位 | 执行方式 | 账号 | 命中原因 | 标题 |");
  lines.push("| --- | --- | --- | --- | --- | --- | --- | --- |");
  for (const item of plan.selected) {
    const c = item.caseData;
    const tierBadge = c.aiMode ? `${c.tier}(${c.aiMode})` : c.tier;
    const execMode = c.cloudAuto ? `云端VM/${c.action.mode}` : `真机/${c.action.mode}`;
    lines.push(
      `| [ ] | \`${c.id}\` | ${c.scene} | ${tierBadge} | ${execMode} | ${c.accountProfile || "-"} | ${item.reasons.join(" ")} | ${c.title} |`
    );
  }
  lines.push("");

  if (plan.skippedLive.length > 0) {
    lines.push(
      `> **费用保护提示**：默认已跳过 **${plan.skippedLive.length} 条**真实大模型付费项（${plan.skippedLive.map((s) => `\`${s.id}\``).join("、")}）。大版本验收请显式追加 \`--include-ai-live\`。`
    );
    lines.push("");
  }

  return `${lines.join("\n")}\n`;
}

async function sha256FileShort(filePath) {
  if (!filePath || !existsSync(filePath)) return null;
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(filePath)) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

function runAutorunExecutable(
  executablePath,
  ctx,
  {
    apiKey,
    testFeedback,
    checkUpdate,
    autorunAction,
    repairIssueIds,
    repairDescription,
    repairImages,
    hasExplicitAutorunAssert,
    timeoutMs,
  }
) {
  return new Promise((resolve) => {
    const resultPath = path.join(ctx.tmpDir, `tm-rd-autorun-${ctx.caseId}-${Date.now()}.json`);
    ctx.autorunResultPath = resultPath;

    const env = {
      ...process.env,
      ...ctx.childEnv,
      MATRIX_SETUP_AUTORUN_RESULT: resultPath,
      MATRIX_SETUP_E2E_KEY_STDIN: "1",
    };
    if (testFeedback) {
      env.MATRIX_SETUP_AUTORUN_TEST_FEEDBACK =
        ctx.mockGateway?.state?.accountProfile === "no-balance" ? "login" : "1";
    }
    if (checkUpdate) {
      env.MATRIX_SETUP_AUTORUN_CHECK_UPDATE = "1";
    }
    if (autorunAction) {
      env.MATRIX_SETUP_AUTORUN_ACTION = autorunAction;
    }
    if (Array.isArray(repairIssueIds) && repairIssueIds.length > 0) {
      env.MATRIX_SETUP_AUTORUN_REPAIR_ISSUE = repairIssueIds.join(",");
    }
    if (repairDescription) {
      env.MATRIX_SETUP_AUTORUN_REPAIR_DESC = repairDescription;
    }
    if (Array.isArray(repairImages) && repairImages.length > 0) {
      const resolvedImgs = repairImages.map((img) => resolveFixturePath(img, ctx));
      env.MATRIX_SETUP_AUTORUN_REPAIR_IMAGES = resolvedImgs.join(path.delimiter);
    }
    if (ctx.prependPathDirs.length > 0) {
      const sep = ctx.isWindows ? ";" : ":";
      env.PATH = `${ctx.prependPathDirs.join(sep)}${sep}${env.PATH || ""}`;
    }

    const child = spawn(executablePath, [], {
      env,
      stdio: ["pipe", "pipe", "pipe"],
    });
    ctx.spawnedChildren.push(child);

    let stdout = "";
    let stderr = "";
    child.stdout?.on("data", (d) => {
      stdout += d.toString("utf8");
    });
    child.stderr?.on("data", (d) => {
      stderr += d.toString("utf8");
    });
    child.stdin?.end(`${apiKey || "sk-tm-mock-local-gateway-000000"}\n`);

    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      try {
        child.kill("SIGKILL");
      } catch {
        // ignore
      }
      resolve({
        ok: false,
        timedOut: true,
        exitCode: null,
        resultPath,
        detail: `autorun 超时 (${Math.round(timeoutMs / 1000)}s)`,
        stdoutTail: stdout.slice(-800),
        stderrTail: stderr.slice(-800),
      });
    }, timeoutMs);
    timer.unref?.();

    child.on("error", (err) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({
        ok: false,
        timedOut: false,
        exitCode: null,
        resultPath,
        detail: `启动安装包失败: ${err.message}`,
      });
    });

    child.on("close", (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      let autorunError = "";
      let parsedDoc = null;
      let parseFailed = "";
      const hasResultFile = existsSync(resultPath);
      if (hasResultFile) {
        try {
          parsedDoc = JSON.parse(readFileSync(resultPath, "utf8"));
          if (typeof parsedDoc?.logFilePath === "string" && parsedDoc.logFilePath.trim()) {
            ctx.appLogFile = parsedDoc.logFilePath.trim();
          }
          if (typeof parsedDoc?.error === "string" && parsedDoc.error.trim()) {
            autorunError = parsedDoc.error.trim();
          }
        } catch (err) {
          parseFailed = err instanceof Error ? err.message : String(err);
        }
      }

      let implicitOutcomeFailure = "";
      if (code === 0 && hasResultFile) {
        if (parseFailed) {
          implicitOutcomeFailure = `解析 autorun 结果 JSON 失败: ${parseFailed}`;
        } else if (!hasExplicitAutorunAssert) {
          // 框架级防假阳性兜底：未配置 autorun_result_assert 时默认要求 ready=true 且无 error
          if (parsedDoc?.ready !== true || parsedDoc?.actionOk === false || autorunError) {
            implicitOutcomeFailure = `autorun 内部未就绪 (ready=${Boolean(parsedDoc?.ready)}, actionOk=${parsedDoc?.actionOk ?? "n/a"}${autorunError ? `, err=${autorunError.slice(0, 180)}` : ""})`;
          }
        }
      }

      const ok = code === 0 && hasResultFile && !implicitOutcomeFailure;
      resolve({
        ok,
        timedOut: false,
        exitCode: code,
        resultPath,
        detail:
          code !== 0
            ? `autorun 退出码 ${code}${stderr.trim() ? ` (${stderr.trim().slice(-200)})` : ""}`
            : !hasResultFile
              ? "autorun 退出 0 但未生成结果 JSON 文件"
              : implicitOutcomeFailure
                ? implicitOutcomeFailure
                : `autorun 退出 0 (result=ok${autorunError ? `, err=${autorunError.slice(0, 180)}` : ""})`,
        stdoutTail: stdout.slice(-800),
        stderrTail: stderr.slice(-800),
      });
    });
  });
}

/**
 * Classify a case without hiding cleanup failures.
 *
 * A cleanup-only failure still blocks the run because it can contaminate the next
 * case. Giving it a separate status keeps that gate while making the report clear
 * that the product assertions themselves passed.
 */
export function classifyCaseStatus({
  fatalError,
  actionResult,
  verifyAutoResults = [],
  verifyManualResults = [],
  cleanupResults = [],
}) {
  const autoFailed = verifyAutoResults.some((r) => !r.ok);
  const manualFailed = verifyManualResults.some((r) => r.status === "fail");
  const cleanupFailed = cleanupResults.some((r) => !r.ok);
  const actionOk = Boolean(actionResult?.ok);
  const passed = !fatalError && actionOk && !autoFailed && !manualFailed && !cleanupFailed;
  const cleanupOnlyFailure =
    cleanupFailed && !fatalError && actionOk && !autoFailed && !manualFailed;

  return {
    passed,
    status: passed ? "PASS" : cleanupOnlyFailure ? "CLEANUP_FAIL" : "FAIL",
    autoFailed,
    manualFailed,
    cleanupFailed,
  };
}

/**
 * Execute a single test case with strict safety guardrails and guaranteed finally cleanup.
 * Supports dependency injection (contextOptions, actionRunner, manualPrompter) for isolated testing.
 */
export async function executeSingleCase(
  caseData,
  {
    allowHostMutation = false,
    nonInteractive = false,
    cloudMode = false,
    liveGateway = false,
    componentsDir = "",
    executable = "",
    apiKey = "",
    contextOptions = {},
    actionRunner = null,
    manualPrompter = null,
    logger = console.log,
  } = {}
) {
  const isIsolated = Boolean(contextOptions.homeDir);
  if (!isIsolated && !allowHostMutation) {
    throw new Error(
      "安全红线拦截：执行真机 Case 会修改本机用户配置目录，请显式传入 --allow-host-mutation 或设置环境变量 TM_REAL_DEVICE_TEST=1"
    );
  }

  const ctx = createBlockContext({
    ...contextOptions,
    caseId: caseData.id,
    allowHostMutation: allowHostMutation || isIsolated,
    cloudMode,
    componentsDir: componentsDir || contextOptions.componentsDir || process.env.TM_THIN_COMPONENTS_DIR || "",
  });

  // Capture current setup.log length before this case starts so log assertions only inspect this case's output
  const initialLogPath = resolvePathTemplate("$APP_LOG_FILE", ctx);
  if (existsSync(initialLogPath)) {
    try {
      ctx.logStartOffset = statSync(initialLogPath).size;
    } catch {
      ctx.logStartOffset = 0;
    }
  }

  const startedAt = Date.now();
  const setupResults = [];
  const verifyAutoResults = [];
  const verifyManualResults = [];
  const cleanupResults = [];
  let actionResult = { ok: true, detail: "skipped" };
  let fatalError = null;

  // Guard against Ctrl+C leaving host dirty
  const onSigint = async () => {
    logger("\n[run-plan] 收到中断信号，正在强制还原真机快照...");
    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
    process.exit(130);
  };
  if (!isIsolated) {
    process.once("SIGINT", onSigint);
  }

  try {
    // 1. Setup phase (ensure at least an implicit snapshot exists before any mutation)
    const setupList = Array.isArray(caseData.setup) ? caseData.setup : [];
    const hasExplicitSnapshot = setupList.some((s) => s.block === "snapshot_home_paths");
    if (setupList.length > 0 && !hasExplicitSnapshot) {
      const snapRes = await runBlock(
        "setup",
        {
          block: "snapshot_home_paths",
          paths: [
            "~/.claude",
            "~/.codex",
            "~/.gemini",
            "~/.grok",
            "~/.cc-switch",
            "$MANAGED_BIN_DIR",
            "$CODEX_BIN_DIR",
          ],
        },
        ctx
      );
      setupResults.push({ block: "snapshot_home_paths (implicit)", ...snapRes });
      if (!snapRes.ok) {
        throw new Error(`隐式快照备份失败，已中止避免污染主机: ${snapRes.detail}`);
      }
    }

    // In --cloud mode, start 0-cost local Mock gateway before setup blocks when the case does not
    // declare its own gateway, so fixtures referencing $GATEWAY_URL resolve to the active Mock URL.
    const autoCloudMock = cloudMode && !liveGateway && caseData.aiMode !== "live";
    if (autoCloudMock) {
      const hasExplicitGateway = setupList.some((s) => s.block === "start_mock_gateway");
      if (!hasExplicitGateway) {
        const gwRes = await runBlock(
          "setup",
          {
            block: "start_mock_gateway",
            behavior: "probe_ok",
            mockSite: true,
            accountProfile: caseData.accountProfile || "full",
          },
          ctx
        );
        setupResults.push({ block: "start_mock_gateway (cloud-auto)", ...gwRes });
        if (!gwRes.ok) {
          throw new Error(`云端自动 Mock 网关启动失败: ${gwRes.detail}`);
        }
      }
    }

    for (const call of setupList) {
      const res = await runBlock("setup", call, ctx);
      setupResults.push({ block: call.block, ...res });
      if (!res.ok) {
        throw new Error(`setup 积木 ${call.block} 失败: ${res.detail}`);
      }
    }

    if (autoCloudMock) {
      const effectiveComponentsDir = componentsDir || process.env.TM_THIN_COMPONENTS_DIR || "";
      const hasExplicitDownload = setupList.some(
        (s) => s.block === "start_mock_download_origin"
      );
      if (effectiveComponentsDir && !hasExplicitDownload) {
        const dlRes = await runBlock(
          "setup",
          {
            block: "start_mock_download_origin",
            mode: "range_resume",
            componentsDir: effectiveComponentsDir,
          },
          ctx
        );
        setupResults.push({ block: "start_mock_download_origin (cloud-auto)", ...dlRes });
        if (!dlRes.ok) {
          throw new Error(`云端自动本地组件下载源启动失败: ${dlRes.detail}`);
        }
      }
    }

    // 2. Action phase (supports multi-run repeatRuns + repeatResetPaths for cache-reuse verification)
    const timeoutMs = (caseData.timeoutSeconds || 300) * 1000;
    const totalRuns = Number.isInteger(caseData.action.repeatRuns) && caseData.action.repeatRuns > 1
      ? caseData.action.repeatRuns
      : 1;
    const repeatResetPaths = Array.isArray(caseData.action.repeatResetPaths)
      ? caseData.action.repeatResetPaths
      : [];
    const verifyListForAction = Array.isArray(caseData.verifyAuto) ? caseData.verifyAuto : [];
    const hasExplicitAutorunAssert = verifyListForAction.some(
      (v) => v && typeof v === "object" && v.block === "autorun_result_assert"
    );
    const requiresAutorun =
      caseData.action.mode === "autorun" ||
      Boolean(caseData.action.autorunAction) ||
      (cloudMode && caseData.cloudAuto === true);

    if (typeof actionRunner === "function" || (requiresAutorun && Boolean(executable))) {
      if (typeof actionRunner !== "function" && !existsSync(executable)) {
        actionResult = {
          ok: false,
          detail: `指定的 --executable 不存在: ${executable}`,
        };
      } else {
        // Optional preInstall bootstrap: provision real managed CLIs cleanly first,
        // then reset mock gateway counters and inject post-install fault before testing standalone actions (e.g. repair:claude).
        if (caseData.action.preInstall === true && typeof actionRunner !== "function") {
          const preRes = await runAutorunExecutable(executable, ctx, {
            apiKey,
            testFeedback: false,
            checkUpdate: false,
            autorunAction: "install",
            repairIssueIds: [],
            repairDescription: "",
            repairImages: [],
            hasExplicitAutorunAssert: false,
            timeoutMs,
          });
          if (!preRes.ok) {
            throw new Error(`前置基线安装 (action.preInstall) 失败: ${preRes.detail}`);
          }
          if (ctx.mockGateway) {
            resetMockGatewayTelemetry(ctx.mockGateway);
          }
          const postPreSetup = Array.isArray(caseData.action.postPreInstallSetup)
            ? caseData.action.postPreInstallSetup
            : [];
          for (const call of postPreSetup) {
            const res = await runBlock("setup", call, ctx);
            setupResults.push({ block: `${call.block} (postPreInstall)`, ...res });
            if (!res.ok) {
              throw new Error(`postPreInstallSetup 积木 ${call.block} 失败: ${res.detail}`);
            }
          }
          const curLogPath = resolvePathTemplate("$APP_LOG_FILE", ctx);
          if (existsSync(curLogPath)) {
            try {
              ctx.logStartOffset = statSync(curLogPath).size;
            } catch {
              // keep previous offset
            }
          }
        }

        for (let runIndex = 1; runIndex <= totalRuns; runIndex += 1) {
          if (runIndex > 1 && repeatResetPaths.length > 0) {
            for (const rawResetPath of repeatResetPaths) {
              const resolvedResetPath = resolvePathTemplate(rawResetPath, ctx);
              await removePathWithRetry(resolvedResetPath, ctx.isWindows);
            }
          }
          if (typeof actionRunner === "function") {
            actionResult = await actionRunner(caseData, ctx, runIndex);
          } else {
            actionResult = await runAutorunExecutable(executable, ctx, {
              apiKey,
              testFeedback: Boolean(caseData.action.testFeedback),
              checkUpdate: Boolean(caseData.action.checkUpdate),
              autorunAction: caseData.action.autorunAction || "",
              repairIssueIds: caseData.action.repairIssueIds || [],
              repairDescription: caseData.action.repairDescription || "",
              repairImages: caseData.action.repairImages || [],
              hasExplicitAutorunAssert,
              timeoutMs,
            });
          }
          if (ctx.mockDownloadOrigin?.state) {
            ctx.mockDownloadOrigin.state.completedRuns = runIndex;
            if (runIndex === 1) {
              ctx.mockDownloadOrigin.state.assetHitsAfterFirstRun =
                ctx.mockDownloadOrigin.state.assetDownloadHits;
            }
          }
          if (!actionResult.ok) {
            if (totalRuns > 1) {
              actionResult = {
                ...actionResult,
                detail: `[第 ${runIndex}/${totalRuns} 轮] ${actionResult.detail}`,
              };
            }
            break;
          }
        }
      }
    } else if (requiresAutorun) {
      actionResult = {
        ok: false,
        detail:
          "自动执行/云端用例未提供 --executable（或 DESKTOP_EXECUTABLE），已拒绝静默跳过以避免假阳性",
      };
    } else {
      logger(`\n--- [${caseData.id}] ${caseData.title} ---`);
      if (Object.keys(ctx.childEnv).length > 0) {
        logger("需带入以下环境覆写启动安装器：");
        for (const [k, v] of Object.entries(ctx.childEnv)) {
          logger(`  ${k}=${v}`);
        }
      }
      logger("操作步骤：");
      caseData.action.steps.forEach((step, idx) => logger(`  ${idx + 1}. ${step}`));
      if (!nonInteractive) {
        const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
        try {
          await rl.question("完成上述操作后按 Enter 开始自动核验...");
        } finally {
          rl.close();
        }
        actionResult = { ok: true, detail: "人工操作已确认完成" };
      } else {
        actionResult = {
          ok: false,
          detail: "manual 用例在 --non-interactive 模式下未执行动作，不能在无 actionRunner 时判通过",
        };
      }
    }

    // 3. Auto verification phase
    const verifyList = Array.isArray(caseData.verifyAuto) ? caseData.verifyAuto : [];
    for (const call of verifyList) {
      const res = await runBlock("verifyAuto", call, ctx);
      verifyAutoResults.push({ block: call.block, ...res });
    }

    // 4. Manual verification phase
    const manualList = Array.isArray(caseData.verifyManual) ? caseData.verifyManual : [];
    for (const checkText of manualList) {
      if (typeof manualPrompter === "function") {
        const ans = await manualPrompter(checkText, caseData, ctx);
        verifyManualResults.push({ item: checkText, ...ans });
      } else if (nonInteractive) {
        verifyManualResults.push({ item: checkText, status: "pending", note: "非交互模式待人工确认" });
      } else {
        const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
        try {
          const answer = (await rl.question(`[人工核对] ${checkText} (y=通过 / n=失败 / s=跳过): `))
            .trim()
            .toLowerCase();
          if (answer === "y" || answer === "yes" || answer === "") {
            verifyManualResults.push({ item: checkText, status: "pass", note: "" });
          } else if (answer === "s" || answer === "skip") {
            verifyManualResults.push({ item: checkText, status: "skipped", note: "" });
          } else {
            const note = (await rl.question("  失败备注: ")).trim();
            verifyManualResults.push({ item: checkText, status: "fail", note });
          }
        } finally {
          rl.close();
        }
      }
    }
  } catch (err) {
    fatalError = err instanceof Error ? err.message : String(err);
  } finally {
    if (!isIsolated) {
      process.removeListener("SIGINT", onSigint);
    }
    const cleanupList = Array.isArray(caseData.cleanup) ? caseData.cleanup : [];
    const hasRestore = cleanupList.some((c) => c.block === "restore_home_snapshot");
    for (const call of cleanupList) {
      const res = await runBlock("cleanup", call, ctx);
      cleanupResults.push({ block: call.block, ...res });
    }
    if (!hasRestore) {
      const res = await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
      cleanupResults.push({ block: "restore_home_snapshot (implicit)", ...res });
    }
  }

  const classification = classifyCaseStatus({
    fatalError,
    actionResult,
    verifyAutoResults,
    verifyManualResults,
    cleanupResults,
  });

  return {
    id: caseData.id,
    title: caseData.title,
    scene: caseData.scene,
    tier: caseData.tier,
    aiMode: caseData.aiMode || null,
    ...classification,
    elapsedMs: Date.now() - startedAt,
    fatalError,
    actionResult,
    setupResults,
    verifyAutoResults,
    verifyManualResults,
    cleanupResults,
  };
}

export function renderRunReportMarkdown(results, meta = {}) {
  const passCount = results.filter((r) => r.passed).length;
  const failCount = results.length - passCount;
  const cleanupOnlyFailCount = results.filter((r) => r.status === "CLEANUP_FAIL").length;
  const totalSec = (results.reduce((sum, r) => sum + r.elapsedMs, 0) / 1000).toFixed(1);
  const ranLiveAi = results.some((r) => r.aiMode === "live");
  const pendingManualTotal = results.reduce(
    (sum, r) =>
      sum + r.verifyManualResults.filter((m) => m.status === "pending").length,
    0
  );

  const lines = [];
  lines.push(
    meta.cloudMode
      ? "# Token Matrix GitHub 云端 VM 自动验收报告"
      : "# Token Matrix 真机发版验收报告"
  );
  lines.push("");
  lines.push(`- **验收时间**：${new Date().toISOString()}`);
  lines.push(`- **运行模式**：${meta.cloudMode ? (meta.liveGateway ? "云端 VM 自动验收（线上真实网关）" : "云端 VM 自动验收（0 元本地 Mock 网关）") : "本地真机验收"}`);
  if (meta.cloudMode) {
    lines.push(
      "- **覆盖边界声明**：云端 VM 仅覆盖后端安装状态机、薄包下载缓存、配置落盘、PATH/注册表与真 CLI 探针；**不覆盖** Vue UI/Tauri IPC、系统签名/杀软弹窗、真实计费账本与线上 `token2api` UA 白名单。"
    );
  }
  lines.push(`- **测试机环境**：${os.platform()} ${os.arch()} (${os.release()})`);
  if (meta.executable) {
    lines.push(`- **安装包/可执行文件**：\`${path.basename(meta.executable)}\`${meta.executableSha256 ? ` (sha256: \`${meta.executableSha256.slice(0, 16)}...\`)` : ""}`);
  }
  if (meta.filterSummary) lines.push(`- **筛选条件**：${meta.filterSummary}`);
  const pendingSuffix =
    pendingManualTotal > 0 ? `；另有 ${pendingManualTotal} 项人工核对未执行（待真机确认）` : "";
  lines.push(
    `- **总体结论**：${failCount === 0 ? "PASS" : "FAIL"}（自动核验通过 ${passCount} / 失败 ${failCount} / 共 ${results.length} 条${cleanupOnlyFailCount > 0 ? `，其中清理失败 ${cleanupOnlyFailCount} 条` : ""}，耗时 ${totalSec}s${pendingSuffix}）`
  );
  lines.push(`- **是否运行真实 AI 付费项**：${ranLiveAi ? "是" : "否（0 真实 AI 救火费）"}`);
  lines.push("");
  lines.push("| 结果 | 编号 | 标题 | 自动核验 | 人工确认 | 耗时 |");
  lines.push("| --- | --- | --- | --- | --- | --- |");

  for (const r of results) {
    const autoPass = r.verifyAutoResults.filter((x) => x.ok && !x.skipped).length;
    const autoTotal = r.verifyAutoResults.filter((x) => !x.skipped).length;
    const manualPending = r.verifyManualResults.filter((m) => m.status === "pending").length;
    const manualPass = r.verifyManualResults.filter((m) => m.status === "pass").length;
    const manualSummary =
      r.verifyManualResults.length === 0
        ? "-"
        : manualPending === r.verifyManualResults.length
          ? `待真机(${manualPending})`
          : manualPending > 0
            ? `${manualPass}/${r.verifyManualResults.length} (待真机 ${manualPending})`
            : `${manualPass}/${r.verifyManualResults.length}`;
    lines.push(
      `| ${r.status || (r.passed ? "PASS" : "FAIL")} | \`${r.id}\` | ${r.title} | ${autoPass}/${autoTotal} | ${manualSummary} | ${(r.elapsedMs / 1000).toFixed(1)}s |`
    );
  }
  lines.push("");

  const failed = results.filter((r) => !r.passed);
  if (failed.length > 0) {
    lines.push("## 失败项明细");
    lines.push("");
    for (const f of failed) {
      lines.push(`### ${f.id} — ${f.title}`);
      if (f.status === "CLEANUP_FAIL") {
        lines.push("- **结果分类**：清理失败（动作与自动核验均已通过，但测试环境未完全还原）");
      }
      if (f.fatalError) lines.push(`- **执行异常**：${f.fatalError}`);
      if (!f.actionResult.ok) lines.push(`- **动作异常**：${f.actionResult.detail}`);
      for (const v of f.verifyAutoResults.filter((x) => !x.ok)) {
        lines.push(`- **自动核验失败 [${v.block}]**：${v.detail}`);
      }
      for (const m of f.verifyManualResults.filter((x) => x.status === "fail")) {
        lines.push(`- **人工核对失败**：${m.item}${m.note ? `（备注：${m.note}）` : ""}`);
      }
      for (const c of f.cleanupResults.filter((x) => !x.ok)) {
        lines.push(`- **清理异常 [${c.block}]**：${c.detail}`);
      }
      lines.push("");
    }
  }

  return `${lines.join("\n")}\n`;
}

function printHelp() {
  console.log(`Token Matrix 真机测试点将台与执行器

子命令:
  plan   按代码改动或预设套餐筛选发版真机用例（只读，不修改宿主机）
  run    在真机上执行选中的用例（需 --allow-host-mutation 或 TM_REAL_DEVICE_TEST=1）

常用选项:
  --since <git-ref>          对比 <git-ref>..HEAD 变动文件自动点将（如 v0.4.0）
  --changed-files <a,b>      显式传入变动文件列表（跳过 git diff）
  --preset <name>            预设套餐: ${Object.keys(PRESETS).join(" | ")}
  --platform <os>            目标平台: windows | macos | linux | all（plan 默认 all，run 默认当前系统）
  --id <case-id>             指定单条 Case ID（可重复）
  --ids <id1,id2>            逗号分隔指定多条 Case ID
  --include-ai-live          显式开启真实大模型付费验收用例（默认关闭防烧钱）
  --include-draft            包含 status="draft" 的草稿用例
  --out <path>               plan 模式输出 Markdown 勾选清单路径
  --json                     plan 模式输出结构化 JSON
  --allow-host-mutation      run 模式安全锁（等价于 TM_REAL_DEVICE_TEST=1）
  --cloud                    云端 VM 自动模式（自动筛选 cloudAuto=true、启动 0 元 Mock 网关、非交互执行）
  --live-gateway             配合 --cloud 时强制连线上真实网关（需配合 --api-key-env）
  --components-dir <dir>     thin 模式本地预压缩组件导出目录（等价于 TM_THIN_COMPONENTS_DIR）
  --executable <path>        run 模式被测桌面安装包可执行文件路径
  --api-key-env <ENV_NAME>   run 模式从指定环境变量读取测试 API Key（不落命令行历史）
  --non-interactive          run 模式不阻塞等待键盘确认
  --report <path>            run 模式自定义验收报告 Markdown 路径`);
}

async function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    return;
  }

  const allCases = await loadAllCases({ casesDir: CASES_DIR });
  const changedFiles =
    opts.changedFiles.length > 0
      ? opts.changedFiles
      : opts.since
        ? getGitChangedFiles(opts.since, REPO_ROOT)
        : [];

  const platform =
    opts.platform || (opts.command === "run" ? normalizePlatformName(process.platform) : "all");

  const hasDiffScope = Boolean(opts.since || opts.changedFiles.length > 0);
  const effectivePreset =
    opts.preset || (opts.cloudMode && opts.ids.length === 0 && !hasDiffScope ? "cloud" : "");

  const plan = selectCases(allCases, {
    platform,
    changedFiles,
    diffMode: hasDiffScope,
    preset: effectivePreset,
    ids: opts.ids,
    includeAiLive: opts.includeAiLive,
    includeDraft: opts.includeDraft,
    onlyCloudAuto: opts.cloudMode && opts.ids.length === 0,
  });

  if (opts.command === "plan") {
    if (opts.json) {
      console.log(
        JSON.stringify(
          {
            platform: plan.platform,
            preset: plan.preset,
            since: opts.since || null,
            changedFilesCount: plan.changedFilesCount,
            selectedCount: plan.selected.length,
            costEstimate: estimateCostSummary(plan.selected),
            selected: plan.selected.map((s) => ({
              id: s.caseData.id,
              title: s.caseData.title,
              scene: s.caseData.scene,
              tier: s.caseData.tier,
              aiMode: s.caseData.aiMode || null,
              mode: s.caseData.action.mode,
              accountProfile: s.caseData.accountProfile || null,
              reasons: s.reasons,
            })),
            skippedLive: plan.skippedLive,
          },
          null,
          2
        )
      );
      return;
    }

    const md = renderPlanMarkdown(plan, { since: opts.since });
    if (opts.out) {
      await fs.mkdir(path.dirname(path.resolve(opts.out)), { recursive: true });
      await fs.writeFile(opts.out, md, "utf8");
      console.log(`[run-plan] 已导出 ${plan.selected.length} 条发版清单 -> ${opts.out}`);
    } else {
      process.stdout.write(md);
    }
    return;
  }

  if (opts.command === "run") {
    if (plan.selected.length === 0) {
      console.log("[run-plan] 未命中任何可执行的 Case（如要跑真实 AI 项请加 --include-ai-live）。");
      return;
    }
    const results = [];
    for (const item of plan.selected) {
      const res = await executeSingleCase(item.caseData, {
        allowHostMutation: opts.allowHostMutation,
        nonInteractive: opts.nonInteractive,
        cloudMode: opts.cloudMode,
        liveGateway: opts.liveGateway,
        componentsDir: opts.componentsDir,
        executable: opts.executable,
        apiKey: opts.apiKey,
      });
      results.push(res);
      console.log(
        `[run-plan] ${res.status || (res.passed ? "PASS" : "FAIL")} ${res.id} (${(res.elapsedMs / 1000).toFixed(1)}s)`
      );
    }

    const exeSha = await sha256FileShort(opts.executable);
    const stamp = new Date().toISOString().replace(/[:.]/g, "-");
    const reportPath =
      opts.report || path.join(REPORTS_DIR, `report-${plan.platform}-${stamp}.md`);
    await fs.mkdir(path.dirname(path.resolve(reportPath)), { recursive: true });
    const filterParts = [];
    if (effectivePreset) filterParts.push(`preset=${effectivePreset}`);
    if (opts.since) filterParts.push(`since=${opts.since}`);
    if (opts.changedFiles.length > 0) filterParts.push(`changedFiles=${opts.changedFiles.length}`);
    if (opts.ids.length > 0) filterParts.push(`ids=${opts.ids.join(",")}`);
    const reportMd = renderRunReportMarkdown(results, {
      cloudMode: opts.cloudMode,
      liveGateway: opts.liveGateway,
      executable: opts.executable,
      executableSha256: exeSha,
      filterSummary: filterParts.join(", "),
    });
    await fs.writeFile(reportPath, reportMd, "utf8");
    console.log(`[run-plan] 验收报告已写入 -> ${reportPath}`);

    if (results.some((r) => !r.passed)) {
      process.exitCode = 1;
    }
    return;
  }

  throw new Error(`未知子命令: ${opts.command}（仅支持 plan | run）`);
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main().catch((err) => {
    console.error(`[run-plan] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  });
}
