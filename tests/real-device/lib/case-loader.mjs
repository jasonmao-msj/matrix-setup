import fs from "node:fs/promises";
import path from "node:path";
import { CASES_DIR, FIXTURES_DIR, REPO_ROOT, normalizePlatformName } from "../blocks/paths.mjs";
import { validateBlockCall } from "../blocks/registry.mjs";

export const VALID_SCENES = [
  "A-新用户",
  "B-老用户脏电脑",
  "C-网络与系统",
  "D-AI救火与维护",
  "E-发版与服务",
];

export const VALID_TIERS = ["ci-basic", "bundle-check", "device-core", "ai-repair"];
export const VALID_STATUSES = ["active", "draft", "deprecated"];
export const VALID_PLATFORMS = ["windows", "macos", "linux"];
export const VALID_ACCOUNT_PROFILES = [
  "full",
  "partial",
  "no-gpt",
  "no-balance",
  "fresh-subsidy",
  "subscription-only",
];
export const MAX_ALWAYS_RUN_ON_RELEASE = 10;
export const MAX_LIVE_SELECTED = 3;

// Preset tag definitions for quick pre-release selection
export const PRESETS = {
  smoke: {
    description: "日常小改动：仅跑发版必跑核心底线用例（约 10~15 分钟，0 AI 救火费）",
    includeAlwaysRun: true,
    tags: ["smoke"],
    includeAiLive: false,
  },
  installer: {
    description: "改动安装/配置/卸载核心逻辑：覆盖全部主流程与脏电脑/网络兼容用例",
    includeAlwaysRun: true,
    tags: [
      "smoke",
      "legacy-config",
      "ccswitch",
      "custom-dirs",
      "proxy-managed",
      "path",
      "network",
      "thin",
      "restore",
      "msi",
      "permissions",
    ],
    includeAiLive: false,
  },
  upgrade: {
    description: "升级 5 大上游工具版本：覆盖伴随文件、旧版升级不降级、瘦包下载与网关 UA 兼容",
    includeAlwaysRun: true,
    tags: ["smoke", "upgrade", "bundle", "desktop", "thin", "upstream-upgrade", "gateway"],
    includeAiLive: false,
  },
  "ai-repair": {
    description: "改动 AI 自愈/常驻 AI 修复/服务端 SKILL：覆盖全部 0 元 Mock AI 编排（大版加 --include-ai-live）",
    includeAlwaysRun: false,
    tiers: ["ai-repair"],
    tags: ["ai-repair", "site-config"],
    includeAiLive: false,
  },
  cloud: {
    description: "GitHub 云端 VM 全自动验收（0 元 Mock 网关，覆盖全部 cloudAuto=true 非付费项）",
    includeAllActive: true,
    onlyCloudAuto: true,
    includeAiLive: false,
  },
  "device-only": {
    description: "发版前真机不可替代清单（云端 VM 无法真测的 UI/签名/坏代理/中文路径/真实账本/线上 UA 项）",
    includeAllActive: true,
    excludeCloudAuto: true,
    includeAiLive: false,
  },
  full: {
    description: "大版本全量真机验收：覆盖所有启用用例（默认仍跳过真实 AI 付费项，需显式 --include-ai-live）",
    includeAllActive: true,
    includeAiLive: false,
  },
};

const CASE_ID_RE = /^[A-E][0-9]{2}-[a-z0-9-]+$/;
const TAG_RE = /^[a-z0-9-]+$/;
const DATE_RE = /^[0-9]{4}-[0-9]{2}-[0-9]{2}$/;

// Public-repo PII / secret guard patterns
const SECRET_PATTERNS = [
  { label: "疑似真实 sk- 密钥", re: /\bsk-(?:live|proj|ant|tm|or)?[a-zA-Z0-9_-]{16,}\b/g },
  { label: "疑似真实 Bearer Token", re: /\bBearer\s+[A-Za-z0-9._-]{20,}\b/gi },
  { label: "疑似私钥材料", re: /-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----/g },
  { label: "疑似真实邮箱地址", re: /\b[A-Za-z0-9._%+-]+@(?!example\.invalid\b)[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b/g },
  { label: "疑似 macOS 本机个人绝对路径", re: /\/Users\/(?!<user>|example|tester)[A-Za-z0-9._-]+\//g },
  { label: "疑似 Windows 本机个人绝对路径", re: /[A-Za-z]:\\Users\\(?!<user>|example|tester)[^\\\s"']+/g },
];

export function scanTextForPiiAndSecrets(text, sourceLabel = "") {
  const findings = [];
  if (typeof text !== "string" || !text) return findings;
  for (const { label, re } of SECRET_PATTERNS) {
    re.lastIndex = 0;
    let m;
    while ((m = re.exec(text)) !== null) {
      const sample = m[0];
      // Allow explicit safe placeholders containing "placeholder" or "example" or "mock"
      if (/placeholder|example|mock-test-key|not-real/i.test(sample)) {
        continue;
      }
      findings.push(
        `${sourceLabel ? `${sourceLabel}: ` : ""}${label} (${sample.slice(0, 8)}...${sample.slice(-4)})`
      );
    }
  }
  return findings;
}

const ALLOWED_TOP_KEYS = new Set([
  "schemaVersion",
  "id",
  "title",
  "scene",
  "tier",
  "status",
  "deprecatedReason",
  "platforms",
  "alwaysRunOnRelease",
  "cloudAuto",
  "watchPaths",
  "tags",
  "aiMode",
  "liveSelected",
  "accountProfile",
  "fromFeedback",
  "setup",
  "action",
  "verifyAuto",
  "verifyManual",
  "cleanup",
  "timeoutSeconds",
]);

const ALLOWED_FEEDBACK_KEYS = new Set([
  "date",
  "reportId",
  "os",
  "appVersion",
  "symptom",
  "rootCause",
  "fixedIn",
]);

/**
 * Validate one parsed case object against the spec contract, block registry,
 * repository watchPaths, fixture existence, and public-repo PII rules.
 */
export async function validateCaseObject(
  doc,
  {
    fileName = "",
    repoRoot = REPO_ROOT,
    fixturesDir = FIXTURES_DIR,
    checkWatchPathsExist = true,
    checkFixturesExist = true,
  } = {}
) {
  const errors = [];
  if (!doc || typeof doc !== "object" || Array.isArray(doc)) {
    return ["Case 根节点必须是 JSON 对象"];
  }

  for (const key of Object.keys(doc)) {
    if (!ALLOWED_TOP_KEYS.has(key)) {
      errors.push(`存在未在 Schema 中声明的顶层字段: ${key}`);
    }
  }

  if (doc.schemaVersion !== 1) errors.push("schemaVersion 必须为 1");
  if (typeof doc.id !== "string" || !CASE_ID_RE.test(doc.id)) {
    errors.push(`id "${doc.id}" 格式无效，需匹配 ^[A-E][0-9]{2}-[a-z0-9-]+$`);
  }
  if (fileName) {
    const expected = `${doc.id}.json`;
    if (fileName !== expected) {
      errors.push(`文件名 "${fileName}" 与 id "${doc.id}" 不一致（期望 "${expected}"）`);
    }
  }

  if (typeof doc.title !== "string" || doc.title.trim().length < 4 || doc.title.length > 80) {
    errors.push("title 长度必须在 4~80 字符之间");
  }
  if (!VALID_SCENES.includes(doc.scene)) {
    errors.push(`scene "${doc.scene}" 非法`);
  } else if (typeof doc.id === "string" && doc.id[0] !== doc.scene[0]) {
    errors.push(`id 前缀 "${doc.id[0]}" 与 scene "${doc.scene}" 不一致`);
  }
  if (!VALID_TIERS.includes(doc.tier)) {
    errors.push(`tier "${doc.tier}" 非法`);
  }
  if (!VALID_STATUSES.includes(doc.status)) {
    errors.push(`status "${doc.status}" 非法`);
  }
  if (doc.status === "deprecated" && (!doc.deprecatedReason || typeof doc.deprecatedReason !== "string")) {
    errors.push("status 为 deprecated 时必须填写 deprecatedReason");
  }

  if (!Array.isArray(doc.platforms) || doc.platforms.length === 0) {
    errors.push("platforms 必须为非空数组");
  } else {
    const seen = new Set();
    for (const p of doc.platforms) {
      if (!VALID_PLATFORMS.includes(p)) errors.push(`未知 platform: ${p}`);
      if (seen.has(p)) errors.push(`platforms 包含重复项: ${p}`);
      seen.add(p);
    }
  }

  if (typeof doc.alwaysRunOnRelease !== "boolean") {
    errors.push("alwaysRunOnRelease 必须为 boolean");
  }

  if (!Array.isArray(doc.watchPaths) || doc.watchPaths.length === 0) {
    errors.push("watchPaths 必须为非空字符串数组");
  } else {
    for (const wp of doc.watchPaths) {
      if (typeof wp !== "string" || !wp.trim()) {
        errors.push("watchPaths 不能含空字符串");
        continue;
      }
      if (checkWatchPathsExist) {
        const clean = wp.replace(/\*.*$/, "").replace(/\/+$/, "");
        const full = path.join(repoRoot, clean);
        try {
          await fs.access(full);
        } catch {
          errors.push(`watchPaths 指向路径在仓库中不存在: ${wp}`);
        }
      }
    }
  }

  if (doc.tags !== undefined) {
    if (!Array.isArray(doc.tags)) {
      errors.push("tags 必须为字符串数组");
    } else {
      const seen = new Set();
      for (const t of doc.tags) {
        if (typeof t !== "string" || !TAG_RE.test(t)) {
          errors.push(`tag "${t}" 必须为小写字母/数字/短横线`);
        }
        if (seen.has(t)) errors.push(`tags 包含重复项: ${t}`);
        seen.add(t);
      }
    }
  }

  if (doc.tier === "ai-repair") {
    if (doc.aiMode !== "mock" && doc.aiMode !== "live") {
      errors.push('tier="ai-repair" 时必须指定 aiMode ("mock" 或 "live")');
    }
  } else if (doc.aiMode !== undefined && doc.aiMode !== "mock" && doc.aiMode !== "live") {
    errors.push(`aiMode "${doc.aiMode}" 非法`);
  }

  if (doc.liveSelected === true && doc.aiMode !== "live") {
    errors.push('liveSelected=true 仅允许用于 aiMode="live" 的用例');
  }

  if (doc.cloudAuto !== undefined && typeof doc.cloudAuto !== "boolean") {
    errors.push("cloudAuto 必须为布尔值");
  }

  if (doc.accountProfile !== undefined && !VALID_ACCOUNT_PROFILES.includes(doc.accountProfile)) {
    errors.push(`accountProfile "${doc.accountProfile}" 非法`);
  }

  if (doc.fromFeedback !== undefined) {
    if (!doc.fromFeedback || typeof doc.fromFeedback !== "object" || Array.isArray(doc.fromFeedback)) {
      errors.push("fromFeedback 必须为对象");
    } else {
      for (const k of Object.keys(doc.fromFeedback)) {
        if (!ALLOWED_FEEDBACK_KEYS.has(k)) {
          errors.push(`fromFeedback 含未声明字段（防 PII 泄露）: ${k}`);
        }
      }
      if (typeof doc.fromFeedback.date !== "string" || !DATE_RE.test(doc.fromFeedback.date)) {
        errors.push("fromFeedback.date 必须为 YYYY-MM-DD");
      }
      if (typeof doc.fromFeedback.symptom !== "string" || doc.fromFeedback.symptom.trim().length < 4) {
        errors.push("fromFeedback.symptom 不能为空且至少 4 字");
      }
    }
  }

  if (!doc.action || typeof doc.action !== "object" || Array.isArray(doc.action)) {
    errors.push("action 必须为对象");
  } else {
    if (doc.action.mode !== "manual" && doc.action.mode !== "autorun") {
      errors.push(`action.mode "${doc.action.mode}" 必须是 manual 或 autorun`);
    }
    if (
      doc.action.autorunAction !== undefined &&
      (typeof doc.action.autorunAction !== "string" || !doc.action.autorunAction.trim())
    ) {
      errors.push("action.autorunAction 必须为非空字符串");
    }
    if (
      doc.action.repairIssueIds !== undefined &&
      (!Array.isArray(doc.action.repairIssueIds) ||
        doc.action.repairIssueIds.some((s) => typeof s !== "string" || !s.trim()))
    ) {
      errors.push("action.repairIssueIds 必须为非空字符串数组");
    }
    if (
      doc.action.repairDescription !== undefined &&
      typeof doc.action.repairDescription !== "string"
    ) {
      errors.push("action.repairDescription 必须为字符串");
    }
    if (doc.action.repairImages !== undefined) {
      if (
        !Array.isArray(doc.action.repairImages) ||
        doc.action.repairImages.length === 0 ||
        doc.action.repairImages.some((s) => typeof s !== "string" || !s.trim())
      ) {
        errors.push("action.repairImages 必须为非空字符串数组");
      } else if (checkFixturesExist) {
        for (const imgName of doc.action.repairImages) {
          if (imgName.includes("..") || path.isAbsolute(imgName)) {
            errors.push(`action.repairImages 包含非法相对路径: ${imgName}`);
            continue;
          }
          try {
            await fs.access(path.join(fixturesDir, imgName));
          } catch {
            errors.push(`action.repairImages 引用的夹具图片不存在: ${imgName}`);
          }
        }
      }
    }
    if (
      doc.action.checkUpdate !== undefined &&
      typeof doc.action.checkUpdate !== "boolean"
    ) {
      errors.push("action.checkUpdate 必须为布尔值");
    }
    if (
      doc.action.preInstall !== undefined &&
      typeof doc.action.preInstall !== "boolean"
    ) {
      errors.push("action.preInstall 必须为布尔值");
    }
    if (doc.action.postPreInstallSetup !== undefined) {
      if (!Array.isArray(doc.action.postPreInstallSetup) || doc.action.postPreInstallSetup.length === 0) {
        errors.push("action.postPreInstallSetup 必须为非空积木数组");
      } else {
        for (let i = 0; i < doc.action.postPreInstallSetup.length; i += 1) {
          const call = doc.action.postPreInstallSetup[i];
          for (const e of validateBlockCall("setup", call)) {
            errors.push(`action.postPreInstallSetup[${i}]: ${e}`);
          }
          if (checkFixturesExist && call && typeof call.fixture === "string") {
            try {
              await fs.access(path.join(fixturesDir, call.fixture));
            } catch {
              errors.push(`action.postPreInstallSetup[${i}]: 引用的 fixture 文件不存在: ${call.fixture}`);
            }
          }
        }
      }
    }
    if (
      doc.action.testFeedback !== undefined &&
      typeof doc.action.testFeedback !== "boolean"
    ) {
      errors.push("action.testFeedback 必须为布尔值");
    }
    if (doc.action.testFeedback === true && doc.action.mode !== "autorun") {
      errors.push('action.testFeedback=true 仅对 action.mode="autorun" 生效，禁止挂在 manual 用例上形成死配置');
    }
    if (
      doc.action.repeatRuns !== undefined &&
      (!Number.isInteger(doc.action.repeatRuns) ||
        doc.action.repeatRuns < 1 ||
        doc.action.repeatRuns > 5)
    ) {
      errors.push("action.repeatRuns 必须为 1~5 之间的整数");
    }
    if (doc.action.repeatResetPaths !== undefined) {
      if (
        !Array.isArray(doc.action.repeatResetPaths) ||
        doc.action.repeatResetPaths.length === 0 ||
        doc.action.repeatResetPaths.some((p) => typeof p !== "string" || !p.trim())
      ) {
        errors.push("action.repeatResetPaths 必须为非空字符串数组");
      }
    }
    if (!Array.isArray(doc.action.steps) || doc.action.steps.length === 0) {
      errors.push("action.steps 必须为非空字符串数组");
    }
  }

  if (doc.timeoutSeconds !== undefined) {
    if (!Number.isInteger(doc.timeoutSeconds) || doc.timeoutSeconds < 10 || doc.timeoutSeconds > 1800) {
      errors.push("timeoutSeconds 必须为 10~1800 之间的整数");
    }
  }

  for (const [phase, list] of [
    ["setup", doc.setup],
    ["verifyAuto", doc.verifyAuto],
    ["cleanup", doc.cleanup],
  ]) {
    if (list === undefined) continue;
    if (!Array.isArray(list)) {
      errors.push(`${phase} 必须为数组`);
      continue;
    }
    for (let i = 0; i < list.length; i++) {
      const call = list[i];
      const blockErrors = validateBlockCall(phase, call);
      for (const e of blockErrors) {
        errors.push(`${phase}[${i}]: ${e}`);
      }
      if (checkFixturesExist && call && typeof call.fixture === "string") {
        const fixturePath = path.join(fixturesDir, call.fixture);
        try {
          await fs.access(fixturePath);
        } catch {
          errors.push(`${phase}[${i}]: 引用的 fixture 文件不存在: ${call.fixture}`);
        }
      }
    }
  }

  if (doc.verifyManual !== undefined) {
    if (!Array.isArray(doc.verifyManual) || doc.verifyManual.some((s) => typeof s !== "string" || s.trim().length < 2)) {
      errors.push("verifyManual 必须为非空字符串数组");
    }
  }

  // Anti-false-positive contract gate for active automated / cloud cases
  if (
    doc.status === "active" &&
    doc.action &&
    typeof doc.action === "object" &&
    !Array.isArray(doc.action)
  ) {
    const isAutoCase =
      doc.cloudAuto === true ||
      doc.action.mode === "autorun" ||
      Boolean(doc.action.autorunAction);
    if (doc.cloudAuto === true && doc.action.mode !== "autorun") {
      errors.push('cloudAuto=true 的启用用例必须声明 action.mode="autorun"，禁止保留 manual 导致假绿');
    }
    if (doc.action.autorunAction && doc.action.mode !== "autorun") {
      errors.push('声明了 action.autorunAction 的用例必须声明 action.mode="autorun"');
    }
    if (isAutoCase) {
      const verifyList = Array.isArray(doc.verifyAuto) ? doc.verifyAuto : [];
      const arBlocks = verifyList.filter(
        (v) => v && typeof v === "object" && v.block === "autorun_result_assert"
      );
      if (arBlocks.length === 0) {
        errors.push(
          "自动执行/cloudAuto 用例必须在 verifyAuto 中包含 autorun_result_assert，防止进程 exit(0) 掩盖内部失败"
        );
      } else if (
        !arBlocks.some(
          (b) => b.expectOutcome !== undefined || b.expectReady !== undefined
        )
      ) {
        errors.push(
          "autorun_result_assert 必须显式指定 expectOutcome 或 expectReady，防止仅校验 action 标签而放过失败结果"
        );
      }
    }
  }

  // Public-repo PII / secret scan across serialized case
  const piiHits = scanTextForPiiAndSecrets(JSON.stringify(doc), doc.id || fileName);
  errors.push(...piiHits);

  return errors;
}

export async function loadAllCases({ casesDir = CASES_DIR } = {}) {
  const entries = await fs.readdir(casesDir, { withFileTypes: true });
  const files = entries
    .filter((e) => e.isFile() && e.name.endsWith(".json"))
    .map((e) => e.name)
    .sort((a, b) => a.localeCompare(b));

  const loaded = [];
  for (const fileName of files) {
    const filePath = path.join(casesDir, fileName);
    const raw = await fs.readFile(filePath, "utf8");
    const doc = JSON.parse(raw);
    loaded.push({ fileName, filePath, caseData: doc });
  }
  return loaded;
}

function normalizePosixPath(p) {
  return String(p || "").replace(/\\/g, "/").replace(/^\.\//, "");
}

export function matchWatchPath(changedFile, watchPattern) {
  const file = normalizePosixPath(changedFile);
  const pat = normalizePosixPath(watchPattern);
  if (!file || !pat) return false;

  if (pat.endsWith("/")) {
    return file.startsWith(pat);
  }
  if (pat.includes("*")) {
    const escaped = pat
      .replace(/[.+?^${}()|[\]\\]/g, "\\$&")
      .replaceAll("**", "__DOUBLE_STAR__")
      .replaceAll("*", "[^/]*")
      .replaceAll("__DOUBLE_STAR__", ".*");
    return new RegExp(`^${escaped}$`).test(file);
  }
  return file === pat || file.startsWith(`${pat}/`);
}

/**
 * Core selection engine used by `run-plan.mjs plan` and `run-plan.mjs run`.
 */
export function selectCases(
  allCases,
  {
    platform = "all",
    changedFiles = [],
    diffMode = false,
    preset = "",
    ids = [],
    includeAiLive = false,
    includeDraft = false,
    onlyCloudAuto = false,
    excludeCloudAuto = false,
  } = {}
) {
  const normPlatform = platform === "all" ? "all" : normalizePlatformName(platform);
  const wantedIds = new Set(ids.filter(Boolean));
  const presetSpec = preset ? PRESETS[preset] : null;
  if (preset && !presetSpec) {
    throw new Error(`未知预设套餐 "${preset}"，可选: ${Object.keys(PRESETS).join(", ")}`);
  }
  const filterOnlyCloud = onlyCloudAuto || Boolean(presetSpec?.onlyCloudAuto);
  const filterExcludeCloud = excludeCloudAuto || Boolean(presetSpec?.excludeCloudAuto);
  const useDiffFilter = Boolean(diffMode || changedFiles.length > 0);

  const selected = [];
  const skippedLive = [];
  const skippedOther = [];

  for (const item of allCases) {
    const c = item.caseData || item;

    if (c.status === "deprecated") {
      skippedOther.push({ id: c.id, reason: "deprecated" });
      continue;
    }
    if (c.status === "draft" && !includeDraft && !wantedIds.has(c.id)) {
      skippedOther.push({ id: c.id, reason: "draft" });
      continue;
    }
    if (normPlatform !== "all" && !c.platforms.includes(normPlatform)) {
      skippedOther.push({ id: c.id, reason: `platform!= ${normPlatform}` });
      continue;
    }

    // Explicit IDs mode
    if (wantedIds.size > 0) {
      if (!wantedIds.has(c.id)) continue;
      if (c.aiMode === "live" && !includeAiLive) {
        skippedLive.push({ id: c.id, title: c.title, reason: "需显式传入 --include-ai-live" });
        continue;
      }
      selected.push({ caseData: c, reasons: ["[指定 ID]"] });
      continue;
    }

    if (filterOnlyCloud && c.cloudAuto !== true) {
      skippedOther.push({ id: c.id, reason: "device-manual-only" });
      continue;
    }
    if (filterExcludeCloud && c.cloudAuto === true) {
      skippedOther.push({ id: c.id, reason: "covered-by-cloud-vm" });
      continue;
    }

    const reasons = [];

    const presetReasons = [];
    if (presetSpec) {
      if (presetSpec.includeAllActive) {
        presetReasons.push(`[预设:${preset}]`);
      } else {
        if (presetSpec.includeAlwaysRun && c.alwaysRunOnRelease) {
          presetReasons.push("[发版必跑]");
        }
        if (Array.isArray(presetSpec.tiers) && presetSpec.tiers.includes(c.tier)) {
          presetReasons.push(`[档位:${c.tier}]`);
        }
        if (Array.isArray(presetSpec.tags) && Array.isArray(c.tags)) {
          const hitTags = c.tags.filter((t) => presetSpec.tags.includes(t));
          if (hitTags.length > 0) {
            presetReasons.push(`[标签:${hitTags.slice(0, 2).join(",")}]`);
          }
        }
      }
    }

    const diffReasons = [];
    if (!presetSpec || useDiffFilter) {
      if ((!presetSpec || presetSpec.includeAllActive || presetSpec.includeAlwaysRun) && c.alwaysRunOnRelease) {
        diffReasons.push("[发版必跑]");
      }
      if (changedFiles.length > 0) {
        const hitFiles = [];
        for (const f of changedFiles) {
          if (c.watchPaths.some((wp) => matchWatchPath(f, wp))) {
            hitFiles.push(path.basename(f));
          }
        }
        if (hitFiles.length > 0) {
          const unique = [...new Set(hitFiles)].slice(0, 3);
          diffReasons.push(`[命中改动:${unique.join(",")}]`);
        }
      }
    }

    if (presetSpec && useDiffFilter) {
      // 同时指定 --preset 与 --since/--changed-files 时：在预设范围内按改动增量筛查并保留发版必跑项
      if (presetReasons.length > 0 && diffReasons.length > 0) {
        for (const r of [...presetReasons, ...diffReasons]) {
          if (!reasons.includes(r)) reasons.push(r);
        }
      }
    } else if (presetSpec) {
      reasons.push(...presetReasons);
    } else {
      reasons.push(...diffReasons);
    }

    if (reasons.length === 0) continue;

    if (c.aiMode === "live" && !includeAiLive) {
      skippedLive.push({ id: c.id, title: c.title, reasons });
      continue;
    }

    selected.push({ caseData: c, reasons });
  }

  selected.sort((a, b) => a.caseData.id.localeCompare(b.caseData.id));
  skippedLive.sort((a, b) => a.id.localeCompare(b.id));

  return {
    selected,
    skippedLive,
    skippedOther,
    platform: normPlatform,
    preset: preset || null,
    changedFilesCount: changedFiles.length,
  };
}
