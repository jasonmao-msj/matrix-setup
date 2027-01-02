import assert from "node:assert/strict";
import fs from "node:fs/promises";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { FIXTURES_DIR, REPO_ROOT } from "./real-device/blocks/paths.mjs";
import { listBlocks } from "./real-device/blocks/registry.mjs";
import {
  MAX_ALWAYS_RUN_ON_RELEASE,
  MAX_LIVE_SELECTED,
  loadAllCases,
  scanTextForPiiAndSecrets,
  selectCases,
  validateCaseObject,
} from "./real-device/lib/case-loader.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));

test("真机案例库：所有 Case 严格符合契约、积木与夹具均存在、watchPaths 均真实存在且无重复 ID", async () => {
  const loaded = await loadAllCases();
  assert.ok(loaded.length >= 26, `预期首批至少 26 条真实 Case，实际 ${loaded.length} 条`);

  const seenIds = new Set<string>();
  const allErrors: string[] = [];

  for (const { fileName, caseData } of loaded) {
    if (seenIds.has(caseData.id)) {
      allErrors.push(`重复 Case ID: ${caseData.id}`);
    }
    seenIds.add(caseData.id);

    const errs = await validateCaseObject(caseData, {
      fileName,
      repoRoot: REPO_ROOT,
      fixturesDir: FIXTURES_DIR,
    });
    for (const e of errs) {
      allErrors.push(`[${fileName}] ${e}`);
    }
  }

  assert.deepEqual(allErrors, [], `Case 契约校验失败:\n${allErrors.join("\n")}`);
});

test("真机案例库：发版必跑数量与真实 AI 精选数量严格满足控费红线", async () => {
  const loaded = await loadAllCases();
  const active = loaded.map((x) => x.caseData).filter((c) => c.status === "active");

  const alwaysRun = active.filter((c) => c.alwaysRunOnRelease);
  assert.ok(
    alwaysRun.length > 0 && alwaysRun.length <= MAX_ALWAYS_RUN_ON_RELEASE,
    `alwaysRunOnRelease 必须控制在 1~${MAX_ALWAYS_RUN_ON_RELEASE} 条（当前 ${alwaysRun.length} 条: ${alwaysRun.map((c) => c.id).join(", ")}）`
  );

  const liveSelected = active.filter((c) => c.aiMode === "live" && c.liveSelected === true);
  assert.ok(
    liveSelected.length <= MAX_LIVE_SELECTED,
    `真实大模型精选 Case 不得超过 ${MAX_LIVE_SELECTED} 条（当前 ${liveSelected.length} 条）`
  );

  // Ensure every registered block has required shape
  const blocks = listBlocks();
  assert.equal(blocks.length, 34, `预期注册 34 块标准积木，实际 ${blocks.length} 块`);
});

test("公开仓防泄露门禁：fixtures/ 文本夹具绝不含真实密钥、邮箱或个人本机路径", async () => {
  const entries = await fs.readdir(FIXTURES_DIR, { withFileTypes: true });
  const violations: string[] = [];

  for (const entry of entries) {
    if (!entry.isFile()) continue;
    if (/\.(png|jpg|jpeg|webp|bin|gz)$/i.test(entry.name)) continue;
    const content = await fs.readFile(path.join(FIXTURES_DIR, entry.name), "utf8");
    violations.push(...scanTextForPiiAndSecrets(content, `fixtures/${entry.name}`));
  }

  assert.deepEqual(violations, [], `fixtures 触发公开仓 PII/密钥门禁:\n${violations.join("\n")}`);
});

test("点将台筛选引擎：按改动文件精准点将、按平台过滤、且默认屏蔽真实 AI 付费项", async () => {
  const loaded = await loadAllCases();

  // 1. 仅改动 ccswitch.rs：必须命中 B01/B06/B09，且不带出真实 AI 付费项
  const ccPlan = selectCases(loaded, {
    platform: "windows",
    changedFiles: ["src-tauri/src/installer/ccswitch.rs"],
    includeAiLive: false,
  });
  const ccIds = new Set(ccPlan.selected.map((s) => s.caseData.id));
  assert.ok(ccIds.has("B01-claude-legacy-litellm"), "改动 ccswitch.rs 应命中 B01");
  assert.ok(ccIds.has("B09-ccswitch-custom-config-dirs"), "改动 ccswitch.rs 应命中 B09");
  assert.ok(
    ccIds.has("B22-codex-imagegen-guard-and-legacy-card-cleanup"),
    "改动 ccswitch.rs 应命中 B22"
  );
  assert.ok(
    ccIds.has("B23-grok-build-install-upgrade-and-switch"),
    "改动 ccswitch.rs 应命中 B23"
  );
  assert.ok(
    !ccPlan.selected.some((s) => s.caseData.aiMode === "live"),
    "未传 --include-ai-live 时绝不能选中真实 AI 付费 Case"
  );
  assert.ok(
    !ccPlan.selected.some((s) => !s.caseData.platforms.includes("windows")),
    "platform=windows 时不应混入 macOS 专属 Case"
  );

  // 2. 改动 doctor/mod.rs：默认仅命中 0 元 mock AI Case，跳过 live AI；显式开启才放行
  const docNoLive = selectCases(loaded, {
    platform: "windows",
    changedFiles: ["src-tauri/src/doctor/mod.rs"],
    includeAiLive: false,
  });
  assert.ok(
    docNoLive.selected.some((s) => s.caseData.id === "D01-ai-heal-zero-trust-mock"),
    "改动 doctor/mod.rs 应命中 0 元 Mock D01"
  );
  assert.ok(
    docNoLive.skippedLive.some((s) => s.id === "D02-ai-heal-live-windows"),
    "未开 --include-ai-live 时 D02 应出现在 skippedLive 费用保护提示中"
  );

  const docWithLive = selectCases(loaded, {
    platform: "windows",
    changedFiles: ["src-tauri/src/doctor/mod.rs"],
    includeAiLive: true,
  });
  assert.ok(
    docWithLive.selected.some((s) => s.caseData.id === "D02-ai-heal-live-windows"),
    "显式 --include-ai-live 时应选中 Win 精选真实 AI 用例 D02"
  );
  assert.ok(
    !docWithLive.selected.some((s) => s.caseData.id === "D03-ai-heal-live-macos"),
    "Windows 平台不应选中 macOS 真实 AI 用例 D03"
  );

  // 3. 改动 bundle/downloader.rs：应命中 C05 瘦包下载回退用例
  const dlPlan = selectCases(loaded, {
    platform: "macos",
    changedFiles: ["src-tauri/src/bundle/downloader.rs"],
  });
  assert.ok(
    dlPlan.selected.some((s) => s.caseData.id === "C05-thin-cos-fallback-and-cache-integrity"),
    "改动 downloader.rs 应命中 C05"
  );

  // 3b. 改动 orca_plugin.rs 或内嵌钱包插件产物：必须命中 B16
  for (const changed of [
    "src-tauri/src/installer/orca_plugin.rs",
    "src-tauri/resources/orca-wallet-plugin/src/worker.ts",
  ]) {
    const walletPlan = selectCases(loaded, {
      platform: "windows",
      changedFiles: [changed],
    });
    assert.ok(
      walletPlan.selected.some(
        (s) => s.caseData.id === "B16-orca-wallet-plugin-handoff-and-dedup"
      ),
      `改动 ${changed} 应命中 B16`
    );
  }

  // 4. 预设套餐 upgrade 应命中 E03（上游 UA 兼容）
  const upgPlan = selectCases(loaded, {
    platform: "all",
    preset: "upgrade",
  });
  assert.ok(
    upgPlan.selected.some((s) => s.caseData.id === "E03-upstream-ua-gateway-compat"),
    "upgrade 预设应命中 E03"
  );

  // 5. cloud 与 device-only 预设应严格互斥且共同覆盖全部非 live 启用 Case
  const cloudWin = selectCases(loaded, { platform: "windows", preset: "cloud" });
  const deviceWin = selectCases(loaded, { platform: "windows", preset: "device-only" });
  const cloudIds = new Set(cloudWin.selected.map((s) => s.caseData.id));
  const deviceIds = new Set(deviceWin.selected.map((s) => s.caseData.id));
  assert.ok(cloudIds.size >= 15, `Windows 云端自动套餐应覆盖至少 15 条，实际 ${cloudIds.size}`);
  assert.ok(deviceIds.size >= 5, `Windows 真机不可替代套餐应保留至少 5 条，实际 ${deviceIds.size}`);
  for (const id of cloudIds) {
    assert.ok(!deviceIds.has(id), `cloud 与 device-only 不应重叠: ${id}`);
  }
  assert.ok(cloudIds.has("A04-partial-auth-and-invalid-accounts"));
  assert.ok(cloudIds.has("A07-wallet-min-balance-gate-block"));
  assert.ok(cloudIds.has("A08-subscription-zero-balance-install-pass"));
  assert.ok(cloudIds.has("B01-claude-legacy-litellm"));
  assert.ok(cloudIds.has("B06-ccswitch-running-active-and-restore"));
  assert.ok(cloudIds.has("B16-orca-wallet-plugin-handoff-and-dedup"));
  assert.ok(cloudIds.has("B19-agy-switch-to-official-card-clears-gateway"));
  assert.ok(cloudIds.has("B20-codex-dangling-model-catalog-and-conflict-heal"));
  assert.ok(cloudIds.has("B21-gateway-catalog-uncurated-safe-degrade"));
  assert.ok(cloudIds.has("B22-codex-imagegen-guard-and-legacy-card-cleanup"));
  assert.ok(cloudIds.has("B23-grok-build-install-upgrade-and-switch"));
  assert.ok(cloudIds.has("B29-tm-media-v070-mcp-and-claude-timeout"));
  assert.ok(cloudIds.has("C05-thin-cos-fallback-and-cache-integrity"));
  assert.ok(cloudIds.has("C08-windows-orca-nsis-no-pipe-hang-and-version-settle"));
  assert.ok(cloudIds.has("D01-ai-heal-zero-trust-mock"));
  assert.ok(cloudIds.has("D04-manual-ai-repair-panel-and-billing"));
  assert.ok(cloudIds.has("D05-update-prompt-and-cli-uninstall-heal"));
  assert.ok(cloudIds.has("E02-install-metrics-report-pipeline"));

  const cloudMac = selectCases(loaded, { platform: "macos", preset: "cloud" });
  const cloudMacIds = new Set(cloudMac.selected.map((s) => s.caseData.id));
  assert.ok(cloudMacIds.has("A07-wallet-min-balance-gate-block"));
  assert.ok(cloudMacIds.has("A08-subscription-zero-balance-install-pass"));
  assert.ok(cloudMacIds.has("B21-gateway-catalog-uncurated-safe-degrade"));
  assert.ok(cloudMacIds.has("B22-codex-imagegen-guard-and-legacy-card-cleanup"));
  assert.ok(cloudMacIds.has("C07-macos-readonly-shell-profile-atomic-replace"));
  assert.ok(!cloudMacIds.has("C08-windows-orca-nsis-no-pipe-hang-and-version-settle"));

  const cloudLinux = selectCases(loaded, { platform: "linux", preset: "cloud" });
  const cloudLinuxIds = new Set(cloudLinux.selected.map((s) => s.caseData.id));
  assert.ok(cloudLinuxIds.size >= 20, `Linux 云端自动套餐应覆盖至少 20 条，实际 ${cloudLinuxIds.size}`);
  assert.ok(cloudLinuxIds.has("A01-clean-install"));
  assert.ok(cloudLinuxIds.has("A08-subscription-zero-balance-install-pass"));
  assert.ok(cloudLinuxIds.has("B08-shadow-cli-conflict-env-and-win-hot-swap"));
  assert.ok(cloudLinuxIds.has("B16-orca-wallet-plugin-handoff-and-dedup"));
  assert.ok(cloudLinuxIds.has("B18-claude-probe-version-rejected-deterministic-upgrade"));
  assert.ok(cloudLinuxIds.has("B22-codex-imagegen-guard-and-legacy-card-cleanup"));
  assert.ok(cloudLinuxIds.has("C05-thin-cos-fallback-and-cache-integrity"));
  assert.ok(!cloudLinuxIds.has("C08-windows-orca-nsis-no-pipe-hang-and-version-settle"));
  assert.ok(!cloudLinuxIds.has("A02-os-security-gatekeeper-smartscreen"));

  const smokeLinux = selectCases(loaded, { platform: "linux", preset: "smoke" });
  assert.ok(
    smokeLinux.selected.some((s) => s.caseData.id === "A01-clean-install"),
    "Linux smoke 套餐必须覆盖 A01-clean-install"
  );

  // 6. preset="cloud" 与 --since/changedFiles 联用时，仅保留 cloudAuto 范围内的发版必跑项与命中改动项
  const incCloudWin = selectCases(loaded, {
    platform: "windows",
    preset: "cloud",
    changedFiles: ["src-tauri/src/installer/orca_plugin.rs"],
    diffMode: true,
  });
  const incCloudIds = new Set(incCloudWin.selected.map((s) => s.caseData.id));
  assert.ok(incCloudIds.has("A01-clean-install"), "增量 cloud 点将必须保留发版必跑项");
  assert.ok(
    incCloudIds.has("B16-orca-wallet-plugin-handoff-and-dedup"),
    "增量 cloud 点将必须命中改动文件对应的 cloudAuto 用例"
  );
  assert.ok(
    incCloudIds.size < cloudIds.size,
    `增量 cloud 点将应显著少于全量 cloud（增量 ${incCloudIds.size} vs 全量 ${cloudIds.size}）`
  );
  assert.ok(
    incCloudWin.selected.every((s) => s.caseData.cloudAuto === true),
    "增量 cloud 点将不得混入非 cloudAuto 真机用例"
  );

  // 无文件改动但显式传 diffMode=true（例如 --since <当前tag>）时仅跑发版必跑 cloudAuto 项
  const emptyDiffCloud = selectCases(loaded, {
    platform: "windows",
    preset: "cloud",
    changedFiles: [],
    diffMode: true,
  });
  assert.ok(emptyDiffCloud.selected.length > 0, "空改动 diffMode 仍应保留发版必跑项");
  assert.ok(
    emptyDiffCloud.selected.every((s) => s.caseData.alwaysRunOnRelease && s.caseData.cloudAuto === true),
    "空改动 diffMode + cloud 应仅包含 alwaysRunOnRelease 且 cloudAuto=true 用例"
  );
  assert.ok(deviceIds.has("A02-os-security-gatekeeper-smartscreen"));
  assert.ok(deviceIds.has("A03-deeplink-cold-and-warm"));
  // 云端 VM 无法真测的账本/非回环坏代理/中文空格非管理员/线上 UA 必须保留在真机清单
  for (const deviceOnlyId of [
    "A05-probe-subsidy-tristate-and-log-redaction",
    "C01-broken-local-proxy-direct-fallback",
    "C02-windows-cjk-space-path-and-reg-expand-sz",
    "E03-upstream-ua-gateway-compat",
  ]) {
    assert.ok(!cloudIds.has(deviceOnlyId), `${deviceOnlyId} 不应列入云端自动套餐以免虚绿`);
    assert.ok(deviceIds.has(deviceOnlyId), `${deviceOnlyId} 应归入 device-only 真机清单`);
  }
  assert.ok(root.length > 0);
});

test("防假阳性契约门禁：拒绝 cloudAuto+manual、缺失 autorun_result_assert、空洞断言与 manual+testFeedback 死配置", async () => {
  const baseValid = {
    schemaVersion: 1,
    id: "A99-anti-false-positive",
    title: "防假阳性静态契约门禁校验样本",
    scene: "A-新用户",
    tier: "device-core",
    status: "active",
    platforms: ["windows", "macos"],
    alwaysRunOnRelease: false,
    cloudAuto: true,
    watchPaths: ["src-tauri/src/lib.rs"],
    action: {
      mode: "autorun",
      steps: ["自动执行安装"],
    },
    verifyAuto: [
      {
        block: "autorun_result_assert",
        expectOutcome: "ready",
      },
    ],
  };

  assert.deepEqual(
    await validateCaseObject(baseValid, { checkWatchPathsExist: false, checkFixturesExist: false }),
    []
  );

  // 1. cloudAuto=true 但 mode="manual" -> 必须报错拦截
  const errManualCloud = await validateCaseObject(
    { ...baseValid, action: { mode: "manual", steps: ["手点安装"] } },
    { checkWatchPathsExist: false, checkFixturesExist: false }
  );
  assert.ok(
    errManualCloud.some((e) => e.includes('action.mode="autorun"')),
    `应拦截 cloudAuto+manual: ${errManualCloud.join("; ")}`
  );

  // 2. autorun 用例缺少 autorun_result_assert -> 必须报错拦截
  const errMissingAssert = await validateCaseObject(
    { ...baseValid, verifyAuto: [{ block: "log_no_secret_leak" }] },
    { checkWatchPathsExist: false, checkFixturesExist: false }
  );
  assert.ok(
    errMissingAssert.some((e) => e.includes("autorun_result_assert")),
    `应拦截缺失 autorun_result_assert: ${errMissingAssert.join("; ")}`
  );

  // 3. autorun_result_assert 仅写 expectAction 未写 expectOutcome/expectReady -> 必须报错拦截
  const errHollowAssert = await validateCaseObject(
    {
      ...baseValid,
      verifyAuto: [{ block: "autorun_result_assert", expectAction: "repair:claude" }],
    },
    { checkWatchPathsExist: false, checkFixturesExist: false }
  );
  assert.ok(
    errHollowAssert.some((e) => e.includes("expectOutcome 或 expectReady")),
    `应拦截无结果校验的空洞断言: ${errHollowAssert.join("; ")}`
  );

  // 4. manual 用例挂载 testFeedback=true 死配置 -> 必须报错拦截
  const errDeadFeedback = await validateCaseObject(
    {
      ...baseValid,
      cloudAuto: false,
      action: { mode: "manual", testFeedback: true, steps: ["手点反馈"] },
      verifyAuto: [{ block: "log_no_secret_leak" }],
    },
    { checkWatchPathsExist: false, checkFixturesExist: false }
  );
  assert.ok(
    errDeadFeedback.some((e) => e.includes("action.testFeedback=true")),
    `应拦截 manual+testFeedback 死配置: ${errDeadFeedback.join("; ")}`
  );
});
