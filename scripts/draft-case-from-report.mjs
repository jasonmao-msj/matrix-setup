#!/usr/bin/env node
/**
 * Phase 3: 从线上异常报告或本地导出的反馈单，一键起草脱敏的真机测试 Case 草稿（status: "draft"）
 *
 * 支持数据源：
 *   1. 官网管理后台安装指标 API（需 x-api-key，授予 downloads.read 权限）：
 *      TM_ADMIN_API_KEY=xxx node scripts/draft-case-from-report.mjs --list-failed
 *      TM_ADMIN_API_KEY=xxx node scripts/draft-case-from-report.mjs --from-metrics <report-uuid> --slug <short-slug>
 *   2. 离线/本地导出的 metrics/:id JSON 文件：
 *      node scripts/draft-case-from-report.mjs --from-metrics-file /path/to/metric.json --slug <short-slug>
 *   3. 本地导出的 token2api /v1/feedback 落盘 JSON 文件（token2api 当前无 HTTP GET 管理接口）：
 *      node scripts/draft-case-from-report.mjs --from-feedback-file /path/to/feedback.json --slug <short-slug>
 *
 * 公开仓脱敏红线（强制执行）：
 *   - 强制剥离 userId / userEmail / keyFingerprint，绝不写入原始 logs 文本
 *   - 对 symptom / rootCause 自动清洗邮箱、API Key、Bearer Token、个人绝对路径、私网/本地 IP
 *   - 写出前自动通过 Schema 与公开仓 PII/密钥门禁校验，且固定写入 status: "draft" 待人工审核转正
 */

import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { CASES_DIR, REPO_ROOT } from "../tests/real-device/blocks/paths.mjs";
import {
  loadAllCases,
  scanTextForPiiAndSecrets,
  validateCaseObject,
} from "../tests/real-device/lib/case-loader.mjs";

const DEFAULT_SITE_URL = "https://www.token-matrix.com";

export function sanitizePublicText(raw, maxLen = 360) {
  if (typeof raw !== "string") return "";
  let s = raw
    // Strip ANSI escape codes & newlines
    .replace(/\u001b\[[0-9;]*m/g, "")
    .replace(/[\r\n\t]+/g, " ")
    // Strip API keys & Bearer tokens
    .replace(/\bBearer\s+[A-Za-z0-9._-]{8,}\b/gi, "Bearer <redacted>")
    .replace(/\bsk-[A-Za-z0-9_-]{8,}\b/gi, "<redacted-key>")
    .replace(/\b(?:cak|tm)_[A-Za-z0-9_-]{8,}\b/gi, "<redacted-key>")
    // Strip email addresses
    .replace(/\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b/g, "<redacted-email>")
    // Strip macOS / Linux / Windows personal absolute paths
    .replace(/\/Users\/[^/\s"'`]+/g, "~")
    .replace(/\/home\/[^/\s"'`]+/g, "~")
    .replace(/[A-Za-z]:\\Users\\[^\\\s"'`]+/g, "~")
    // Strip private / custom proxy hostnames with ports
    .replace(/\b(?:10|172\.(?:1[6-9]|2\d|3[01])|192\.168)\.\d{1,3}\.\d{1,3}(?::\d+)?\b/g, "<internal-ip>")
    .replace(/\s+/g, " ")
    .trim();

  if (s.length > maxLen) {
    s = `${s.slice(0, Math.max(0, maxLen - 3)).trim()}...`;
  }
  return s;
}

function normalizeOs(rawOs = "") {
  const lower = String(rawOs).toLowerCase();
  if (lower.includes("win")) return "windows";
  if (lower.includes("mac") || lower.includes("darwin")) return "macos";
  return "windows/macos";
}

function normalizeDate(rawDate) {
  if (typeof rawDate === "string") {
    const m = /^(\d{4}-\d{2}-\d{2})/.exec(rawDate.trim());
    if (m) return m[1];
  }
  return new Date().toISOString().slice(0, 10);
}

function slugify(raw, fallback = "user-report") {
  const clean = String(raw || "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 40);
  return clean || fallback;
}

function inferScenarioHints(text, components = [], aiFallback = false) {
  const hay = `${text} ${components.join(" ")}`.toLowerCase();

  if (aiFallback || /doctor|ai修复|ai 修复|自愈|repair/.test(hay)) {
    return {
      scene: "D-AI救火与维护",
      tier: "ai-repair",
      aiMode: "mock",
      watchPaths: ["src-tauri/src/doctor/", "src-tauri/src/repair.rs", "src-tauri/src/installer/mod.rs"],
      tags: ["ai-repair", "from-feedback"],
      setup: [
        { block: "snapshot_home_paths", paths: ["$MANAGED_BIN_DIR", "~/.claude", "~/.codex", "~/.gemini"] },
        { block: "start_mock_gateway", behavior: "doctor_noop_lie_success", mockSite: true },
      ],
      verifyAuto: [{ block: "log_no_secret_leak" }],
    };
  }

  if (/proxy|代理|timeout|超时|tls|cert|证书|cos|download|下载|network/.test(hay)) {
    return {
      scene: "C-网络与系统",
      tier: "device-core",
      aiMode: undefined,
      watchPaths: ["src-tauri/src/bundle/downloader.rs", "src-tauri/src/auth.rs", "src-tauri/src/update.rs"],
      tags: ["network", "from-feedback"],
      setup: [
        { block: "snapshot_home_paths", paths: ["~/.claude", "~/.codex", "~/.gemini", "~/.cc-switch"] },
        { block: "set_proxy_env", url: "http://127.0.0.1:19999" },
      ],
      verifyAuto: [{ block: "log_no_secret_leak" }],
    };
  }

  if (/claude|litellm|opus|sonnet|haiku|anthropic/.test(hay)) {
    return {
      scene: "B-老用户脏电脑",
      tier: "device-core",
      aiMode: undefined,
      watchPaths: ["src-tauri/src/installer/ccswitch.rs", "src-tauri/src/installer/verify.rs", "src-tauri/src/models.rs"],
      tags: ["claude", "legacy-config", "from-feedback"],
      setup: [
        { block: "snapshot_home_paths", paths: ["~/.claude", "~/.cc-switch"] },
        { block: "write_file", path: "~/.claude/settings.json", fixture: "claude-litellm-dirty.json" },
      ],
      verifyAuto: [
        { block: "json_keys_absent", path: "~/.claude/settings.json", keys: ["model", "env.ANTHROPIC_MODEL"] },
        { block: "log_no_secret_leak" },
      ],
    };
  }

  if (/codex|config\.toml|code-mode-host|companion/.test(hay)) {
    return {
      scene: "B-老用户脏电脑",
      tier: "device-core",
      aiMode: undefined,
      watchPaths: ["src-tauri/src/installer/ccswitch.rs", "src-tauri/src/installer/cli.rs", "src-tauri/src/bundle/mod.rs"],
      tags: ["codex", "legacy-config", "from-feedback"],
      setup: [
        { block: "snapshot_home_paths", paths: ["~/.codex", "$MANAGED_BIN_DIR"] },
        { block: "write_file", path: "~/.codex/config.toml", fixture: "codex-deprecated-keys.toml" },
      ],
      verifyAuto: [
        { block: "toml_assert", path: "~/.codex/config.toml", presentKeys: ["model_provider"] },
        { block: "log_no_secret_leak" },
      ],
    };
  }

  if (/agy|antigravity|gemini|mcp_config|modelprovider/.test(hay)) {
    return {
      scene: "B-老用户脏电脑",
      tier: "device-core",
      aiMode: undefined,
      watchPaths: ["src-tauri/src/installer/ccswitch.rs", "src-tauri/src/installer/verify.rs"],
      tags: ["agy", "legacy-config", "from-feedback"],
      setup: [
        { block: "snapshot_home_paths", paths: ["~/.gemini"] },
        { block: "write_file", path: "~/.gemini/config/mcp_config.json", fixture: "agy-broken-mcp.json" },
      ],
      verifyAuto: [{ block: "log_no_secret_leak" }],
    };
  }

  if (/acl|permission|反馈|feedback|metrics|上报|unknown_client/.test(hay)) {
    return {
      scene: "E-发版与服务",
      tier: "device-core",
      aiMode: undefined,
      watchPaths: ["src-tauri/src/feedback.rs", "src-tauri/src/site_config.rs", "src-tauri/capabilities/default.json"],
      tags: ["feedback", "from-feedback"],
      setup: [],
      verifyAuto: [{ block: "log_no_secret_leak" }],
    };
  }

  return {
    scene: "B-老用户脏电脑",
    tier: "device-core",
    aiMode: undefined,
    watchPaths: ["src-tauri/src/installer/mod.rs", "src-tauri/src/installer/verify.rs"],
    tags: ["from-feedback"],
    setup: [{ block: "snapshot_home_paths", paths: ["~/.claude", "~/.codex", "~/.gemini", "~/.cc-switch"] }],
    verifyAuto: [{ block: "log_no_secret_leak" }],
  };
}

export async function nextSequenceNumber(sceneLetter, casesDir = CASES_DIR) {
  let maxNum = 0;
  try {
    const existing = await loadAllCases({ casesDir });
    const re = new RegExp(`^${sceneLetter}(\\d{2})-`);
    for (const item of existing) {
      const m = re.exec(item.caseData.id);
      if (m) {
        maxNum = Math.max(maxNum, Number.parseInt(m[1], 10));
      }
    }
  } catch {
    // Empty or non-existent dir starts at 01
  }
  return String(maxNum + 1).padStart(2, "0");
}

/**
 * Pure transformer: converts either a `/api/admin/downloads/metrics/:id` detail record
 * or a `/v1/feedback` exported JSON record into a sanitized `status: "draft"` Case object.
 * Strictly strips userId, userEmail, keyFingerprint, and raw logs.
 */
export async function buildDraftCaseFromReport(
  sourceRecord,
  {
    sourceKind = "metrics",
    slug = "",
    seqNum = "",
    casesDir = CASES_DIR,
  } = {}
) {
  if (!sourceRecord || typeof sourceRecord !== "object" || Array.isArray(sourceRecord)) {
    throw new Error("输入报告必须为 JSON 对象");
  }

  // Extract ONLY non-PII structural fields; explicitly ignore userId, userEmail, keyFingerprint, logs
  let reportId = "";
  let dateStr = "";
  let osRaw = "";
  let appVersion = "";
  let rawSymptom = "";
  let rawRootHint = "";
  let failedComponents = [];
  let aiFallback = false;

  if (sourceKind === "metrics") {
    reportId = sanitizePublicText(String(sourceRecord.id || ""), 64);
    dateStr = normalizeDate(sourceRecord.createdAt);
    osRaw = sourceRecord.device?.os || sourceRecord.device?.target || "";
    appVersion = sanitizePublicText(String(sourceRecord.appVersion || "unknown"), 32);
    aiFallback = Boolean(sourceRecord.aiFallback);
    failedComponents = Array.isArray(sourceRecord.components)
      ? sourceRecord.components
          .filter((c) => c && c.status && c.status !== "ready" && c.status !== "skipped")
          .map((c) => String(c.id || c.title || ""))
      : [];
    const parts = [sourceRecord.summary, sourceRecord.errorMessage]
      .filter((x) => typeof x === "string" && x.trim())
      .join(" | ");
    rawSymptom = parts || `安装结果 ${sourceRecord.outcome || "failed"}（组件: ${failedComponents.join(",") || "unknown"}）`;
    const firstAiErr = Array.isArray(sourceRecord.aiTasks)
      ? sourceRecord.aiTasks.find((t) => t?.error || t?.summary)
      : null;
    rawRootHint = firstAiErr ? String(firstAiErr.error || firstAiErr.summary || "") : "";
  } else if (sourceKind === "feedback") {
    reportId = sanitizePublicText(String(sourceRecord.id || sourceRecord.receiptId || ""), 64);
    dateStr = normalizeDate(sourceRecord.created_at || sourceRecord.createdAt);
    osRaw = sourceRecord.os || sourceRecord.host_os || "";
    appVersion = sanitizePublicText(String(sourceRecord.app_version || sourceRecord.appVersion || "unknown"), 32);
    const platformComp = sourceRecord.platform ? [String(sourceRecord.platform)] : [];
    const cats = Array.isArray(sourceRecord.categories) ? sourceRecord.categories.map(String) : [];
    failedComponents = [...platformComp, ...cats];
    rawSymptom = [
      sourceRecord.platform ? `[${sourceRecord.platform}]` : "",
      cats.length ? `(${cats.join("/")})` : "",
      sourceRecord.description || "",
    ]
      .filter(Boolean)
      .join(" ");
    rawRootHint = sourceRecord.stage ? `反馈发生阶段: ${sourceRecord.stage}` : "";
  } else {
    throw new Error(`不支持的数据源类型: ${sourceKind}`);
  }

  const symptom = sanitizePublicText(rawSymptom, 360) || "线上用户反馈异常（请人工补充复现描述）";
  const rootCause = sanitizePublicText(rawRootHint, 360) || "待人工补充根因分析";
  const hints = inferScenarioHints(`${symptom} ${rootCause}`, failedComponents, aiFallback);
  const sceneLetter = hints.scene[0];
  const seq = seqNum || (await nextSequenceNumber(sceneLetter, casesDir));
  const cleanSlug = slugify(slug || failedComponents[0] || `report-${reportId.slice(0, 8)}`, "user-report");
  const id = `${sceneLetter}${seq}-${cleanSlug}`;
  const osNorm = normalizeOs(osRaw);
  const platforms =
    osNorm === "windows" ? ["windows"] : osNorm === "macos" ? ["macos"] : ["windows", "macos"];

  const titlePrefix = `用户反馈回归：${symptom.slice(0, 48)}`;
  const title = titlePrefix.length > 76 ? `${titlePrefix.slice(0, 73)}...` : titlePrefix;

  const draft = {
    schemaVersion: 1,
    id,
    title,
    scene: hints.scene,
    tier: hints.tier,
    status: "draft",
    platforms,
    alwaysRunOnRelease: false,
    watchPaths: hints.watchPaths,
    tags: hints.tags,
    ...(hints.aiMode ? { aiMode: hints.aiMode, liveSelected: false } : {}),
    accountProfile: "full",
    fromFeedback: {
      date: dateStr,
      ...(reportId ? { reportId } : {}),
      os: osNorm,
      ...(appVersion ? { appVersion } : {}),
      symptom,
      rootCause,
    },
    setup: hints.setup,
    action: {
      mode: "manual",
      steps: [
        "按 fromFeedback.symptom 复现用户初始环境后运行 Token Matrix 安装助手",
        "执行对应安装/配置/修复操作，确认不再复现原异常",
      ],
    },
    verifyAuto: hints.verifyAuto,
    verifyManual: ["人工确认原线上异常现象已彻底消失，且无新增副作用"],
    cleanup: [{ block: "restore_home_snapshot" }],
  };

  // Hard gate: verify sanitized draft against schema + public-repo PII scanner
  const piiErrors = scanTextForPiiAndSecrets(JSON.stringify(draft), id);
  if (piiErrors.length > 0) {
    throw new Error(`脱敏门禁拦截（禁止落盘可能含 PII 的草稿）:\n- ${piiErrors.join("\n- ")}`);
  }
  const schemaErrors = await validateCaseObject(draft, {
    fileName: `${id}.json`,
    repoRoot: REPO_ROOT,
  });
  if (schemaErrors.length > 0) {
    throw new Error(`生成的草稿未通过契约校验:\n- ${schemaErrors.join("\n- ")}`);
  }

  return draft;
}

async function fetchJsonWithApiKey(url, apiKey) {
  if (!apiKey) {
    throw new Error("缺少管理端 API Key，请设置环境变量 TM_ADMIN_API_KEY（需 downloads.read 权限）");
  }
  const res = await fetch(url, {
    headers: {
      "x-api-key": apiKey,
      Accept: "application/json",
    },
    signal: AbortSignal.timeout(15_000),
  });
  if (!res.ok) {
    throw new Error(`请求 ${url} 失败: HTTP ${res.status}`);
  }
  return res.json();
}

function parseArgs(argv) {
  const opts = {
    siteUrl: process.env.TM_SITE_URL || DEFAULT_SITE_URL,
    apiKey: process.env.TM_ADMIN_API_KEY || "",
    listFailed: false,
    range: "30d",
    filter: "failed",
    fromMetricsId: "",
    fromMetricsFile: "",
    fromFeedbackFile: "",
    slug: "",
    outDir: CASES_DIR,
    write: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "-h" || a === "--help") opts.help = true;
    else if (a === "--site-url" && argv[i + 1]) opts.siteUrl = argv[++i].replace(/\/+$/, "");
    else if (a === "--list-failed") opts.listFailed = true;
    else if (a === "--range" && argv[i + 1]) opts.range = argv[++i];
    else if (a === "--filter" && argv[i + 1]) opts.filter = argv[++i];
    else if (a === "--from-metrics" && argv[i + 1]) opts.fromMetricsId = argv[++i].trim();
    else if (a === "--from-metrics-file" && argv[i + 1]) opts.fromMetricsFile = argv[++i];
    else if (a === "--from-feedback-file" && argv[i + 1]) opts.fromFeedbackFile = argv[++i];
    else if (a === "--slug" && argv[i + 1]) opts.slug = argv[++i];
    else if (a === "--out-dir" && argv[i + 1]) opts.outDir = argv[++i];
    else if (a === "--write") opts.write = true;
    else throw new Error(`未知参数: ${a}`);
  }
  return opts;
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help || (!opts.listFailed && !opts.fromMetricsId && !opts.fromMetricsFile && !opts.fromFeedbackFile)) {
    console.log(`从线上安装报告或本地反馈文件起草脱敏真机测试 Case 草稿（status: "draft"）

用法:
  TM_ADMIN_API_KEY=... node scripts/draft-case-from-report.mjs --list-failed [--range 30d] [--filter failed|ai_fallback]
  TM_ADMIN_API_KEY=... node scripts/draft-case-from-report.mjs --from-metrics <uuid> [--slug short-name] [--write]
  node scripts/draft-case-from-report.mjs --from-metrics-file <detail.json> [--slug short-name] [--write]
  node scripts/draft-case-from-report.mjs --from-feedback-file <feedback.json> [--slug short-name] [--write]

说明:
  - 不传 --write 时仅在标准输出预览脱敏后的 Case JSON；传 --write 后写入 tests/real-device/cases/<id>.json（默认 status="draft"）。
  - 严格剥离 userId / userEmail / keyFingerprint / 原始 logs，并通过公开仓 PII 门禁。`);
    return;
  }

  if (opts.listFailed) {
    const url = `${opts.siteUrl}/api/admin/downloads/metrics?range=${encodeURIComponent(opts.range)}&filter=${encodeURIComponent(opts.filter)}&page=1&pageSize=20`;
    const data = await fetchJsonWithApiKey(url, opts.apiKey);
    const items = Array.isArray(data?.items) ? data.items : [];
    console.log(`共拉取 ${items.length} 条记录（已隐藏所有用户标识，仅展示行主键 UUID 与摘要）：`);
    for (const it of items) {
      console.log(
        `- ${it.id} | ${normalizeDate(it.createdAt)} | v${it.appVersion} | ${it.device?.os || "?"}/${it.device?.arch || "?"} | ${it.outcome}${it.aiFallback ? " (ai_fallback)" : ""} | ${sanitizePublicText(it.summary || it.errorMessage || "", 100)}`
      );
    }
    return;
  }

  let record;
  let sourceKind = "metrics";
  if (opts.fromMetricsId) {
    const url = `${opts.siteUrl}/api/admin/downloads/metrics/${encodeURIComponent(opts.fromMetricsId)}`;
    record = await fetchJsonWithApiKey(url, opts.apiKey);
    sourceKind = "metrics";
  } else if (opts.fromMetricsFile) {
    record = JSON.parse(await fs.readFile(opts.fromMetricsFile, "utf8"));
    sourceKind = "metrics";
  } else if (opts.fromFeedbackFile) {
    record = JSON.parse(await fs.readFile(opts.fromFeedbackFile, "utf8"));
    sourceKind = "feedback";
  }

  const draft = await buildDraftCaseFromReport(record, {
    sourceKind,
    slug: opts.slug,
    casesDir: opts.outDir,
  });

  const serialized = `${JSON.stringify(draft, null, 2)}\n`;
  if (opts.write) {
    await fs.mkdir(opts.outDir, { recursive: true });
    const outPath = path.join(opts.outDir, `${draft.id}.json`);
    await fs.writeFile(outPath, serialized, "utf8");
    console.log(`[draft-case] 已生成脱敏草稿 (status="draft") -> ${outPath}`);
    console.log("请人工补充具体的 setup/verifyAuto 积木并复核无误后，将 status 改为 active 再运行 npm test。");
  } else {
    process.stdout.write(serialized);
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main().catch((err) => {
    console.error(`[draft-case] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  });
}
