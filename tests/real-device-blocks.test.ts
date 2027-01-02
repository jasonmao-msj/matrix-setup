import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createBlockContext, resolvePathTemplate } from "./real-device/blocks/paths.mjs";
import { paginationMatches } from "./real-device/blocks/media-pagination.mjs";
import { v2BlackboxMatches, v2McpFlowMatches } from "./real-device/blocks/media-v2.mjs";
import { runBlock } from "./real-device/blocks/registry.mjs";
import {
  copyDirWithRetry,
  removePathWithRetry,
  terminateManagedProcesses,
} from "./real-device/blocks/snapshot.mjs";
import { parseWindowsRegPathQuery } from "./real-device/blocks/verify-auto.mjs";
import {
  classifyCaseStatus,
  executeSingleCase,
  renderRunReportMarkdown,
} from "./real-device/run-plan.mjs";

async function makeIsolatedCtx(extra = {}) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "tm-rd-block-test-"));
  const homeDir = path.join(root, "home");
  const managedBinDir = path.join(root, "managed-bin");
  const appLogFile = path.join(root, "app-data", "logs", "setup.log");
  const componentCacheDir = path.join(root, "comp-cache");
  await fs.mkdir(homeDir, { recursive: true });
  await fs.mkdir(managedBinDir, { recursive: true });
  await fs.mkdir(path.dirname(appLogFile), { recursive: true });

  const ctx = createBlockContext({
    homeDir,
    managedBinDir,
    appLogFile,
    componentCacheDir,
    tmpDir: root,
    caseId: "unit-test",
    allowHostMutation: true,
    ...extra,
  });

  return {
    root,
    ctx,
    cleanup: async () => {
      if (ctx.mockGateway && typeof ctx.mockGateway.close === "function") {
        await ctx.mockGateway.close().catch(() => {});
        ctx.mockGateway = null;
      }
      if (ctx.mockDownloadOrigin && typeof ctx.mockDownloadOrigin.close === "function") {
        await ctx.mockDownloadOrigin.close().catch(() => {});
        ctx.mockDownloadOrigin = null;
      }
      await fs.rm(root, { recursive: true, force: true });
    },
  };
}

test("快照与安全还原积木：文件修改、新建删除、只读解除与坏软链均可 100% 原子还原", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    const claudeDir = resolvePathTemplate("~/.claude", ctx);
    const settingsPath = path.join(claudeDir, "settings.json");
    await fs.mkdir(claudeDir, { recursive: true });
    await fs.writeFile(settingsPath, '{"theme":"solarized","original":true}\n', "utf8");

    // 1. Snapshot
    const snapRes = await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: ["~/.claude", "$MANAGED_BIN_DIR"],
    }, ctx);
    assert.equal(snapRes.ok, true, snapRes.detail);

    // 2. Mutate: overwrite with dirty fixture, set readonly, add dir collision & broken symlink
    const writeRes = await runBlock("setup", {
      block: "write_file",
      path: "~/.claude/settings.json",
      fixture: "claude-litellm-dirty.json",
    }, ctx);
    assert.equal(writeRes.ok, true, writeRes.detail);

    const roRes = await runBlock("setup", {
      block: "set_readonly",
      path: "~/.claude/settings.json",
      readonly: true,
    }, ctx);
    assert.equal(roRes.ok, true, roRes.detail);

    const colRes = await runBlock("setup", {
      block: "place_dir_collision",
      path: "$MANAGED_BIN_DIR/claude$EXE",
    }, ctx);
    assert.equal(colRes.ok, true, colRes.detail);

    const notExecRes = await runBlock("verifyAuto", {
      block: "file_not_executable",
      path: "$MANAGED_BIN_DIR/claude$EXE",
    }, ctx);
    assert.equal(notExecRes.ok, true, notExecRes.detail);

    // 3. Restore snapshot: must revert original settings.json and remove newly created collision dir
    const restoreRes = await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
    assert.equal(restoreRes.ok, true, restoreRes.detail);

    const restoredText = await fs.readFile(settingsPath, "utf8");
    assert.equal(restoredText, '{"theme":"solarized","original":true}\n');
    assert.equal(existsSync(resolvePathTemplate("$MANAGED_BIN_DIR/claude$EXE", ctx)), false);
  } finally {
    await cleanup();
  }
});

test("CC Switch 脏库积木与配置清洁度核验：覆盖 SQLite、PROXY_MANAGED、自定义目录与 TOML 断言", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    const seedRes = await runBlock("setup", {
      block: "seed_ccswitch_db",
      legacyProvider: {
        id: "litellm",
        appType: "claude",
        name: "LiteLLM",
        isCurrent: 1,
      },
      proxyEnabled: false,
      customConfigDirs: {
        claude: "~/custom-claude-dir",
      },
    }, ctx);
    assert.equal(seedRes.ok, true, seedRes.detail);

    // Verify DB & settings.json pointer currently point to litellm
    const dbCheck1 = await runBlock("verifyAuto", {
      block: "ccswitch_db_assert",
      appType: "claude",
      expectCurrentId: "litellm",
      expectAbsentIds: ["tokenmatrix-1700000000000"],
      expectProxyDisabled: true,
      checkSettingsJsonPointer: true,
    }, ctx);
    assert.equal(dbCheck1.ok, true, dbCheck1.detail);

    const dbCheckAbsentFail = await runBlock("verifyAuto", {
      block: "ccswitch_db_assert",
      appType: "claude",
      expectCurrentId: "litellm",
      expectAbsentIds: ["litellm"],
    }, ctx);
    assert.equal(dbCheckAbsentFail.ok, false, "存在 expectAbsentIds 指向的记录时必须判失败");

    // Verify customConfigDirs persisted in ~/.cc-switch/settings.json
    const customCheck = await runBlock("verifyAuto", {
      block: "json_keys_present",
      path: "~/.cc-switch/settings.json",
      keys: ["claudeConfigDir", "currentProviderClaude"],
      equals: { currentProviderClaude: "litellm" },
    }, ctx);
    assert.equal(customCheck.ok, true, customCheck.detail);

    // Write deprecated Codex TOML fixture & assert detection works
    await runBlock("setup", {
      block: "write_file",
      path: "~/.codex/config.toml",
      fixture: "codex-deprecated-keys.toml",
    }, ctx);

    const badTomlCheck = await runBlock("verifyAuto", {
      block: "toml_assert",
      path: "~/.codex/config.toml",
      absentTopKeys: ["disable_response_storage"],
    }, ctx);
    assert.equal(badTomlCheck.ok, false, "含废弃顶层键时 toml_assert 必须判失败");

    // Clean TOML passes assertion (including inline table http_headers & features.image_generation)
    await runBlock("setup", {
      block: "write_file",
      path: "~/.codex/config.toml",
      content: 'model_provider = "OpenAI"\nmodel_catalog_json = "token-matrix-model-catalog.json"\n[model_providers.OpenAI]\nwire_api = "responses"\nhttp_headers = { "x-openai-actor-authorization" = "local-image-extension" }\n[features]\nimage_generation = true\n',
    }, ctx);
    const goodTomlCheck = await runBlock("verifyAuto", {
      block: "toml_assert",
      path: "~/.codex/config.toml",
      absentTopKeys: ["disable_response_storage", "network_access", "windows_wsl_setup_acknowledged"],
      absentKeys: ["computer_use.windows.always_allowed_app_ids"],
      presentKeys: [
        "model_provider",
        "model_catalog_json",
        "model_providers.OpenAI.wire_api",
        "model_providers.OpenAI.http_headers.x-openai-actor-authorization",
        "features.image_generation",
      ],
      equals: {
        model_provider: "OpenAI",
        "model_providers.OpenAI.http_headers.x-openai-actor-authorization": "local-image-extension",
        "features.image_generation": true,
      },
    }, ctx);
    assert.equal(goodTomlCheck.ok, true, goodTomlCheck.detail);

    // Nested table / subkey forbidden check (e.g. [computer_use.windows.always_allowed_app_ids])
    await runBlock("setup", {
      block: "write_file",
      path: "~/.codex/config.toml",
      content: 'model_provider = "token_matrix"\n[computer_use.windows.always_allowed_app_ids]\n"msedge.exe" = true\n',
    }, ctx);
    const badNestedToml = await runBlock("verifyAuto", {
      block: "toml_assert",
      path: "~/.codex/config.toml",
      absentKeys: ["computer_use.windows.always_allowed_app_ids"],
    }, ctx);
    assert.equal(badNestedToml.ok, false, "含未识别的 computer_use 子表时 toml_assert 必须判失败");
  } finally {
    await cleanup();
  }
});

test("日志防泄露与 Windows 注册表 PATH 解析核验", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. Clean log passes
    await fs.writeFile(
      ctx.appLogFile,
      "[INFO] doctor.trigger component=claude\n[WARN] doctor finished outcome=exhausted\n",
      "utf8"
    );
    const okLeak = await runBlock("verifyAuto", { block: "log_no_secret_leak" }, ctx);
    assert.equal(okLeak.ok, true, okLeak.detail);

    const okContains = await runBlock("verifyAuto", {
      block: "log_contains",
      patterns: ["doctor.trigger", "outcome=exhausted"],
    }, ctx);
    assert.equal(okContains.ok, true, okContains.detail);

    // 2. Leaked key fails immediately
    const leakedToken = `sk-unit${"A1B2C3D4E5F6G7H8I9J0"}`;
    await fs.appendFile(ctx.appLogFile, `debug token=${leakedToken}\n`, "utf8");
    const badLeak = await runBlock("verifyAuto", { block: "log_no_secret_leak" }, ctx);
    assert.equal(badLeak.ok, false, "日志含明文 sk- 密钥时必须拦截失败");

    // 3. Windows REG_EXPAND_SZ parser (cross-platform pure check)
    const regOkOut = [
      "HKEY_CURRENT_USER\\Environment",
      "    Path    REG_EXPAND_SZ    %LOCALAPPDATA%\\TokenMatrix\\bin;%USERPROFILE%\\AppData\\Local\\Programs\\Git\\cmd",
    ].join("\r\n");
    assert.equal(parseWindowsRegPathQuery(regOkOut, "TokenMatrix\\bin").ok, true);

    const regDegradedOut = [
      "HKEY_CURRENT_USER\\Environment",
      "    Path    REG_SZ    C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin",
    ].join("\r\n");
    assert.equal(
      parseWindowsRegPathQuery(regDegradedOut, "TokenMatrix\\bin").ok,
      false,
      "Path 降级为 REG_SZ 时必须拦截失败"
    );
  } finally {
    await cleanup();
  }
});

test("0 元本地 Mock HTTP 网关与 Mock 瘦包下载源：验证引擎 401 切换、零公网泄露与 Range 206 分片", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. Start mock gateway with codex_401_fallback_claude + mockSite
    const gwStart = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "codex_401_fallback_claude",
      mockSite: true,
    }, ctx);
    assert.equal(gwStart.ok, true, gwStart.detail);
    assert.match(ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL, /^http:\/\/127\.0\.0\.1:\d+$/);
    assert.equal(ctx.childEnv.TOKEN_MATRIX_SITE_URL, ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL);

    // Hit /v1/models, /api/installer/config, Codex doctor (expects 401), Claude doctor (expects 200)
    const base = ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL;
    const modelsRes = await fetch(`${base}/v1/models`);
    assert.equal(modelsRes.status, 200);
    const modelsDoc = await modelsRes.json();
    assert.ok(Array.isArray(modelsDoc.data) && modelsDoc.data.length >= 9);

    const cfgRes = await fetch(`${base}/api/installer/config`);
    assert.equal(cfgRes.status, 200);
    const cfgDoc = await cfgRes.json();
    assert.equal(cfgDoc.probeModels.claude.length, 4);

    // 验证网关原生三端模型发现接口（Codex ?client_version=、Claude anthropic-version 头）
    const codexCatRes = await fetch(`${base}/v1/models?client_version=0.178.0`, {
      headers: { "User-Agent": "codex_cli_rs/0.178.0" },
    });
    assert.equal(codexCatRes.status, 200);
    const codexCatDoc = await codexCatRes.json();
    assert.ok(Array.isArray(codexCatDoc.models) && codexCatDoc.models.length === 2);
    assert.equal(codexCatDoc.models[0].slug, "gpt-6.3-astra");

    const claudeDiscRes = await fetch(`${base}/v1/models?limit=1000`, {
      headers: { "anthropic-version": "2023-06-01", "User-Agent": "claude-cli/2.1.334" },
    });
    assert.equal(claudeDiscRes.status, 200);
    const claudeDiscDoc = await claudeDiscRes.json();
    assert.ok(Array.isArray(claudeDiscDoc.data) && claudeDiscDoc.data.length === 4);
    assert.ok(claudeDiscDoc.data.every((m: { display_name?: unknown }) => m.display_name !== null));

    const codexDocRes = await fetch(`${base}/v1/responses`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ model: "gpt-6.3-astra", input: "FaultContext: fix managed_bin_dir" }),
    });
    assert.equal(codexDocRes.status, 401, "codex_401_fallback_claude 应对 Codex 自愈返回 401");

    const claudeDocRes = await fetch(`${base}/v1/messages`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        model: "claude-opus-5-5",
        messages: [{ role: "user", content: "FaultContext: REPAIR_SKILL" }],
      }),
    });
    assert.equal(claudeDocRes.status, 200, "切换至 Claude 引擎应返回 200");

    const gwAssert = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minDoctorCalls: 2,
      expectEngines: ["codex", "claude"],
      forbidProbeWindow: true,
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(gwAssert.ok, true, gwAssert.detail);

    // 2. Start mock download origin in range_resume mode
    const dlStart = await runBlock("setup", {
      block: "start_mock_download_origin",
      mode: "range_resume",
    }, ctx);
    assert.equal(dlStart.ok, true, dlStart.detail);
    const dlBase = ctx.childEnv.TOKEN_MATRIX_DOWNLOAD_BASE_URL;
    const targetRes = await fetch(`${dlBase}/api/downloads/components/macos-arm64`);
    assert.equal(targetRes.status, 200);
    const targetDoc = await targetRes.json();
    const assetUrl = targetDoc.components.codex.urls[0];
    const partRes = await fetch(assetUrl, { headers: { Range: "bytes=0-15" } });
    assert.equal(partRes.status, 206);
    assert.equal((await partRes.arrayBuffer()).byteLength, 16);

    // 3. Cleanup closes both servers cleanly
    const restoreRes = await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
    assert.equal(restoreRes.ok, true, restoreRes.detail);
    assert.equal(ctx.mockGateway, null);
    assert.equal(ctx.mockDownloadOrigin, null);
  } finally {
    await cleanup();
  }
});

test("真机执行器：无安全锁拒跑主机；隔离目录端到端执行并在异常时强制还原 + 生成 Markdown 验收单", async () => {
  const sampleCase = {
    schemaVersion: 1,
    id: "B99-isolated-smoke",
    title: "隔离执行器端到端冒烟与异常必还原验证",
    scene: "B-老用户脏电脑",
    tier: "device-core",
    status: "active",
    platforms: ["windows", "macos"],
    alwaysRunOnRelease: false,
    watchPaths: ["src-tauri/src/installer/ccswitch.rs"],
    setup: [
      { block: "snapshot_home_paths", paths: ["~/.claude"] },
      { block: "write_file", path: "~/.claude/settings.json", fixture: "claude-litellm-dirty.json" },
    ],
    action: {
      mode: "manual",
      steps: ["模拟安装器清理旧配置"],
    },
    verifyAuto: [
      { block: "json_keys_absent", path: "~/.claude/settings.json", keys: ["model", "env.ANTHROPIC_MODEL"] },
      { block: "json_keys_present", path: "~/.claude/settings.json", keys: ["theme", "env.ANTHROPIC_AUTH_TOKEN"] },
    ],
    verifyManual: ["确认界面无报错"],
    cleanup: [{ block: "restore_home_snapshot" }],
  };

  // 1. Without allowHostMutation & without isolated homeDir -> must refuse
  await assert.rejects(
    () => executeSingleCase(sampleCase, { allowHostMutation: false }),
    /安全红线拦截/
  );

  // 2. Run in isolated tmp homeDir
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "tm-rd-exec-"));
  const homeDir = path.join(root, "home");
  await fs.mkdir(path.join(homeDir, ".claude"), { recursive: true });
  const origFile = path.join(homeDir, ".claude", "settings.json");
  await fs.writeFile(origFile, '{"theme":"pre-existing"}\n', "utf8");

  try {
    const res = await executeSingleCase(sampleCase, {
      contextOptions: { homeDir, tmpDir: root },
      actionRunner: async (_c, ctx) => {
        // Simulate installer cleaning dirty config into clean config
        const p = resolvePathTemplate("~/.claude/settings.json", ctx);
        await fs.writeFile(
          p,
          JSON.stringify({ theme: "dark", env: { ANTHROPIC_AUTH_TOKEN: "mock-clean-token" } }),
          "utf8"
        );
        return { ok: true, detail: "simulated installer success" };
      },
      manualPrompter: async () => ({ status: "pass", note: "ok" }),
      logger: () => {},
    });

    assert.equal(res.passed, true, JSON.stringify(res, null, 2));
    // Verify snapshot restored original content
    assert.equal(await fs.readFile(origFile, "utf8"), '{"theme":"pre-existing"}\n');

    const md = renderRunReportMarkdown([res], { filterSummary: "id=B99-isolated-smoke" });
    assert.match(md, /PASS/);
    assert.match(md, /B99-isolated-smoke/);
    assert.match(md, /0 真实 AI 救火费/);
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

test("真机报告分类：清理失败继续阻断流水线，但明确标记为 CLEANUP_FAIL", () => {
  const classification = classifyCaseStatus({
    fatalError: null,
    actionResult: { ok: true },
    verifyAutoResults: [{ ok: true }],
    verifyManualResults: [],
    cleanupResults: [{ ok: false, detail: "模拟 Windows ENOTEMPTY" }],
  });
  assert.equal(classification.passed, false);
  assert.equal(classification.status, "CLEANUP_FAIL");

  const md = renderRunReportMarkdown(
    [
      {
        id: "A99-cleanup-only",
        title: "仅清理异常",
        passed: classification.passed,
        status: classification.status,
        elapsedMs: 100,
        fatalError: null,
        actionResult: { ok: true, detail: "ok" },
        verifyAutoResults: [{ ok: true, skipped: false }],
        verifyManualResults: [],
        cleanupResults: [{ ok: false, block: "restore_home_snapshot", detail: "模拟 Windows ENOTEMPTY" }],
      },
    ],
    { cloudMode: true }
  );
  assert.match(md, /CLEANUP_FAIL/);
  assert.match(md, /动作与自动核验均已通过/);
  assert.match(md, /清理失败 1 条/);
});

test("真机执行器：action 抛出异常时 finally 仍必须强制还原快照并关闭 Mock 服务", async () => {
  const failingCase = {
    schemaVersion: 1,
    id: "B98-crash-restore",
    title: "异常中断强制还原与 Mock 清理验证",
    scene: "B-老用户脏电脑",
    tier: "ai-repair",
    aiMode: "mock",
    status: "active",
    platforms: ["windows", "macos"],
    alwaysRunOnRelease: false,
    watchPaths: ["src-tauri/src/doctor/"],
    setup: [
      { block: "snapshot_home_paths", paths: ["~/.claude"] },
      { block: "start_mock_gateway", behavior: "hang_timeout", hangMs: 60000, mockSite: true },
      { block: "corrupt_file", path: "~/.claude/settings.json", kind: "truncated-json" },
    ],
    action: { mode: "manual", steps: ["模拟崩溃"] },
    verifyAuto: [],
    cleanup: [{ block: "restore_home_snapshot" }],
  };

  const root = await fs.mkdtemp(path.join(os.tmpdir(), "tm-rd-crash-"));
  const homeDir = path.join(root, "home");
  await fs.mkdir(path.join(homeDir, ".claude"), { recursive: true });
  const origFile = path.join(homeDir, ".claude", "settings.json");
  await fs.writeFile(origFile, '{"keep":"intact"}\n', "utf8");

  try {
    const res = await executeSingleCase(failingCase, {
      contextOptions: { homeDir, tmpDir: root },
      actionRunner: async () => {
        throw new Error("simulated crash mid-install");
      },
      logger: () => {},
    });

    assert.equal(res.passed, false);
    assert.match(res.fatalError || "", /simulated crash mid-install/);
    // Original file MUST be restored even after crash
    assert.equal(await fs.readFile(origFile, "utf8"), '{"keep":"intact"}\n');
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

test("进阶积木边界：corrupt_file、place_shadow_cli_on_path、isolate_component_cache、Mock 下载异常与 autorun_result_assert", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx();
  try {
    await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: ["~/.claude", "$MANAGED_BIN_DIR"],
    }, ctx);

    // 1. corrupt_file utf8-bom + json_keys_present BOM 容错
    const bomPath = resolvePathTemplate("~/.claude/bom.json", ctx);
    await fs.mkdir(path.dirname(bomPath), { recursive: true });
    await fs.writeFile(bomPath, '{"theme":"dark"}\n', "utf8");
    const bomRes = await runBlock("setup", {
      block: "corrupt_file",
      path: "~/.claude/bom.json",
      kind: "utf8-bom",
    }, ctx);
    assert.equal(bomRes.ok, true, bomRes.detail);
    const bomCheck = await runBlock("verifyAuto", {
      block: "json_keys_present",
      path: "~/.claude/bom.json",
      keys: ["theme"],
      equals: { theme: "dark" },
    }, ctx);
    assert.equal(bomCheck.ok, true, bomCheck.detail);

    // 2. isolate_component_cache preloadCorrupt
    const cacheRes = await runBlock("setup", {
      block: "isolate_component_cache",
      preloadCorrupt: true,
    }, ctx);
    assert.equal(cacheRes.ok, true, cacheRes.detail);
    assert.ok(existsSync(ctx.childEnv.TOKEN_MATRIX_COMPONENT_CACHE_DIR));

    // 3. place_shadow_cli_on_path (persistInUserShell=true) + authentic persisted PATH precedence check
    await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: ["$MANAGED_BIN_DIR"],
      includeUserPath: true,
    }, ctx);
    const shadowRes = await runBlock("setup", {
      block: "place_shadow_cli_on_path",
      binaryName: "codex",
      fakeVersion: "codex 0.0.1-shadow",
      persistInUserShell: true,
    }, ctx);
    assert.equal(shadowRes.ok, true, shadowRes.detail);
    const managedCodex = ctx.isWindows
      ? path.join(ctx.managedBinDir, "codex.cmd")
      : resolvePathTemplate("$MANAGED_BIN_DIR/codex", ctx);
    await fs.writeFile(
      managedCodex,
      ctx.isWindows ? "@echo off\r\necho codex 0.178.0\r\n" : "#!/bin/sh\necho codex 0.178.0\n",
      "utf8"
    );
    if (!ctx.isWindows) {
      await fs.chmod(managedCodex, 0o755);
    }
    const shadowDir = ctx.persistedShadowDirs[0];
    if (ctx.isWindows) {
      ctx.mockRegQueryOutput = `HKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    ${shadowDir};${ctx.managedBinDir}\r\n`;
    }
    // Before installer prepends managedBinDir in persisted user profile/registry, shadow MUST win -> path_precedence_ok FAILS
    const precBefore = await runBlock("verifyAuto", {
      block: "path_precedence_ok",
      binaryName: "codex",
    }, ctx);
    assert.equal(precBefore.ok, false, "持久 PATH 尚未将受管目录置顶于 shadow 之前时绝不能假阳性通过");

    // Simulate installer appending `# >>> token-matrix setup >>>` block (Unix) or prepending HKCU Path (Windows)
    if (ctx.isWindows) {
      ctx.mockRegQueryOutput = `HKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    ${ctx.managedBinDir};${shadowDir}\r\n`;
    } else {
      const unixProfiles = ctx.isMacOS ? [".zprofile", ".zshrc"] : [".bashrc", ".profile"];
      for (const rel of unixProfiles) {
        const profPath = path.join(ctx.homeDir, rel);
        const prev = existsSync(profPath) ? await fs.readFile(profPath, "utf8") : "";
        await fs.writeFile(
          profPath,
          `${prev}\n# >>> token-matrix setup >>>\nexport PATH="${ctx.managedBinDir}:$PATH"\n# <<< token-matrix setup <<<\n`,
          "utf8"
        );
      }
    }
    const precRes = await runBlock("verifyAuto", {
      block: "path_precedence_ok",
      binaryName: "codex",
    }, ctx);
    assert.equal(precRes.ok, true, precRes.detail);

    // 4. Mock download origin: cos_timeout_fallback_upstream returns 504 on primary & 200 on fallback
    const dlRes = await runBlock("setup", {
      block: "start_mock_download_origin",
      mode: "cos_timeout_fallback_upstream",
    }, ctx);
    assert.equal(dlRes.ok, true, dlRes.detail);
    const meta = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_DOWNLOAD_BASE_URL}/api/downloads/components/macos-arm64`)).json();
    const urls = meta.components.codex.urls;
    assert.ok(urls.length >= 2, "cos_timeout_fallback_upstream 应提供主备两个下载地址");
    const primaryResp = await fetch(urls[0]);
    assert.equal(primaryResp.status, 504);
    const fallbackResp = await fetch(urls[1]);
    assert.equal(fallbackResp.status, 200);

    // 5. autorun_result_assert against real MATRIX_SETUP_AUTORUN_RESULT schema
    const autorunPath = path.join(root, "autorun-out.json");
    await fs.writeFile(
      autorunPath,
      JSON.stringify({
        ready: true,
        elapsedMs: 12345,
        rows: [
          { id: "orca", status: "ready", modelProbes: [] },
          { id: "codex", status: "ready", modelProbes: [{ model: "gpt-6.3-astra", ok: true }, { model: "gpt-6.2-sol", ok: true }] },
          { id: "claude", status: "ready", modelProbes: [{ model: "claude-opus-5-5", ok: true }] },
        ],
      }),
      "utf8"
    );
    ctx.autorunResultPath = autorunPath;
    const arRes = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectReady: true,
      expectComponents: { orca: "ready", codex: "ready", claude: "ready" },
      expectMinProbes: 3,
    }, ctx);
    assert.equal(arRes.ok, true, arRes.detail);

    const restoreRes = await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
    assert.equal(restoreRes.ok, true, restoreRes.detail);
  } finally {
    await cleanup();
  }
});

test("云端 VM 自动模式：Mock 网关多账号画像、/v1beta/models、真实 thin 组件源、裸 CLI 名与日志偏移隔离", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx({ caseId: "cloud-vm-e2e" });
  try {
    // 1. Bare CLI name ("codex") resolves inside $MANAGED_BIN_DIR (use .cmd on Windows for batch script)
    const managedCodex = ctx.isWindows
      ? path.join(ctx.managedBinDir, "codex.cmd")
      : resolvePathTemplate("$MANAGED_BIN_DIR/codex", ctx);
    await fs.writeFile(
      managedCodex,
      ctx.isWindows ? "@echo off\r\necho codex-cli 0.159.3\r\n" : "#!/bin/sh\necho codex-cli 0.159.3\n",
      "utf8"
    );
    if (!ctx.isWindows) await fs.chmod(managedCodex, 0o755);
    const bareVer = await runBlock("verifyAuto", {
      block: "cli_version_ok",
      binary: "codex",
      expectContains: "0.159.3",
    }, ctx);
    assert.equal(bareVer.ok, true, bareVer.detail);

    // 2. Mock gateway accountProfile=partial & GET /v1beta/models + fresh-subsidy two-call gating
    const gwPartial = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "partial",
    }, ctx);
    assert.equal(gwPartial.ok, true, gwPartial.detail);
    const partialModels = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL}/v1/models`)).json();
    const partialIds = new Set(partialModels.data.map((m: { id: string }) => m.id));
    assert.ok(partialIds.has("claude-sonnet-5-5"));
    assert.ok(partialIds.has("claude-haiku-5-5"));
    assert.ok(!partialIds.has("claude-opus-5-5"), "partial 账号不应含 Opus 档位以便校验绝不跨档回填");
    assert.ok(!partialIds.has("claude-fable-5-2"), "partial 账号不应含 Fable 档位以便校验绝不跨档回填");
    assert.ok(!partialModels.data.some((m: { family: string }) => m.family === "gemini"));
    assert.ok(ctx.childEnv.NO_PROXY.includes("127.0.0.1"));

    const gwFresh = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "fresh-subsidy",
    }, ctx);
    assert.equal(gwFresh.ok, true, gwFresh.detail);
    const v1beta = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL}/v1beta/models`)).json();
    assert.ok(v1beta.models.some((m: { name: string }) => m.name === "models/gemini-4-carbon"));
    const probe1 = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_SITE_URL}/api/installer/probe/start`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ models: ["gpt-6.3-astra"] }),
    })).json();
    const probe2 = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_SITE_URL}/api/installer/probe/start`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ models: ["gpt-6.3-astra"] }),
    })).json();
    assert.equal(probe1.eligible, true);
    assert.equal(probe2.eligible, false);
    assert.equal(probe2.reason, "already_subsidized");

    // Doctor request carrying probe_nonce ("tmprobe-...") & x-tm-install-probe header must still count as doctorCalls
    const docWithNonceResp = await fetch(`${ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL}/v1/responses`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-tm-install-probe": "tmprobe-mock-0001",
      },
      body: JSON.stringify({
        model: "gpt-6.3-astra",
        input: "你是 Token Matrix 桌面安装器的 AI 兜底自愈引擎（安装诊断会话标识：`tmprobe-mock-0001`），请查看 fault-context.json 并在确定性验证器检查前修复。",
      }),
    });
    assert.equal(docWithNonceResp.status, 200);
    assert.equal(ctx.mockGateway.state.doctorCalls, 1);

    // 3. Real thin components directory backed start_mock_download_origin (504 -> fallback 206)
    const thinExportDir = path.join(root, "thin-export");
    const targetDir = path.join(thinExportDir, "macos-arm64");
    await fs.mkdir(targetDir, { recursive: true });
    const fakeGz = Buffer.from("REAL_THIN_COMPONENT_STREAM_PAYLOAD_0123456789");
    await fs.writeFile(path.join(targetDir, "codex-0.159.3-macos-arm64.gz"), fakeGz);
    await fs.writeFile(
      path.join(targetDir, "target-components.json"),
      JSON.stringify({
        target: "macos-arm64",
        components: {
          codex: {
            version: "0.159.3",
            filename: "codex",
            assetName: "codex-0.159.3-macos-arm64.gz",
            sha256: "a".repeat(64),
            size: 100,
            compression: "gzip",
            compressedSha256: "b".repeat(64),
            compressedSize: fakeGz.length,
          },
        },
      }),
      "utf8"
    );
    const dlReal = await runBlock("setup", {
      block: "start_mock_download_origin",
      mode: "cos_timeout_fallback_upstream",
      componentsDir: thinExportDir,
    }, ctx);
    assert.equal(dlReal.ok, true, dlReal.detail);
    assert.equal(ctx.mockDownloadOrigin.state.realComponentsBacked, true);
    const realMeta = await (await fetch(`${ctx.childEnv.TOKEN_MATRIX_DOWNLOAD_BASE_URL}/api/downloads/components/macos-arm64`)).json();
    assert.equal(realMeta.components.codex.version, "0.159.3");
    const failResp = await fetch(realMeta.components.codex.urls[0]);
    assert.equal(failResp.status, 504);
    const rangeResp = await fetch(realMeta.components.codex.urls[1], {
      headers: { range: "bytes=0-15" },
    });
    assert.equal(rangeResp.status, 206);
    assert.equal(await rangeResp.text(), "REAL_THIN_COMPON");

    // 4. executeSingleCase cloudMode auto-starts mock gateway + isolates logStartOffset
    const preLogPath = path.join(root, "logs", "setup.log");
    await fs.mkdir(path.dirname(preLogPath), { recursive: true });
    await fs.writeFile(preLogPath, "[OLD_CASE] stale marker OLD_MARKER_SHOULD_NOT_MATCH\n", "utf8");

    const cloudCase = {
      schemaVersion: 1,
      id: "B97-cloud-auto-isolated",
      title: "云端自动模式自启 Mock 网关且隔离旧日志",
      scene: "B-老用户脏电脑",
      tier: "device-core",
      status: "active",
      platforms: ["windows", "macos"],
      alwaysRunOnRelease: false,
      cloudAuto: true,
      watchPaths: ["src-tauri/src/lib.rs"],
      accountProfile: "partial",
      setup: [{ block: "snapshot_home_paths", paths: ["~/.claude"] }],
      action: { mode: "manual", steps: ["模拟云端自动执行"] },
      verifyAuto: [
        { block: "log_contains", patterns: ["NEW_CASE_MARKER"] },
        { block: "log_no_secret_leak" },
      ],
      cleanup: [{ block: "restore_home_snapshot" }],
    };

    let sawCloudGateway = "";
    const cloudRes = await executeSingleCase(cloudCase, {
      cloudMode: true,
      nonInteractive: true,
      contextOptions: {
        homeDir: path.join(root, "home"),
        managedBinDir: path.join(root, "bin"),
        appLogFile: preLogPath,
        tmpDir: path.join(root, "tmp"),
      },
      actionRunner: async (_c, runCtx) => {
        sawCloudGateway = runCtx.childEnv.TOKEN_MATRIX_GATEWAY_URL || "";
        await fs.appendFile(preLogPath, "[NEW_CASE] NEW_CASE_MARKER ok\n", "utf8");
        return { ok: true, detail: "cloud mock action ok" };
      },
      logger: () => {},
    });
    assert.equal(cloudRes.passed, true, JSON.stringify(cloudRes, null, 2));
    assert.match(sawCloudGateway, /^http:\/\/127\.0\.0\.1:\d+$/);

    // Verify stale marker from before logStartOffset does NOT satisfy log_contains
    const staleCheckCase = {
      ...cloudCase,
      id: "B96-stale-log-isolation",
      verifyAuto: [{ block: "log_contains", patterns: ["OLD_MARKER_SHOULD_NOT_MATCH"] }],
    };
    const staleRes = await executeSingleCase(staleCheckCase, {
      cloudMode: true,
      nonInteractive: true,
      contextOptions: {
        homeDir: path.join(root, "home"),
        managedBinDir: path.join(root, "bin"),
        appLogFile: preLogPath,
        tmpDir: path.join(root, "tmp"),
      },
      actionRunner: async () => {
        await fs.appendFile(preLogPath, "[ANOTHER_CASE] clean line\n", "utf8");
        return { ok: true, detail: "ok" };
      },
      logger: () => {},
    });
    assert.equal(staleRes.passed, false, "旧 Case 残留日志不应命中当前 Case 的 log_contains");

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("Mock 网关新契约：/probe/extend、probeEligible=false 轻量降级断言、clientConstraints、探针头校验与 Agy 云端通道报错", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. probeEligible=false + lightweight model assertions + autorun_result_assert expectMaxProbes
    const gw1 = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      probeEligible: false,
    }, ctx);
    assert.equal(gw1.ok, true, gw1.detail);
    const base1 = ctx.mockGateway.url;

    const startRes = await fetch(`${base1}/api/installer/probe/start`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ models: ["gpt-6.2-sol"] }),
    });
    const startBody = await startRes.json();
    assert.equal(startBody.eligible, false);
    assert.equal(startBody.reason, "already_subsidized");

    const extInactive = await fetch(`${base1}/api/installer/probe/extend`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ sessionId: "none" }),
    });
    assert.equal((await extInactive.json()).extended, false);

    // Send 1 lightweight probe per engine
    await fetch(`${base1}/v1/responses`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gpt-6.2-sol", input: "Reply with only OK-tm-probe-a" }),
    });
    await fetch(`${base1}/v1/messages`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "claude-haiku-5-5", messages: [{ role: "user", content: "Reply with only OK-tm-probe-b" }] }),
    });
    await fetch(`${base1}/v1beta/models/gemini-4-hydrogen:generateContent`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ contents: [{ role: "user", parts: [{ text: "Reply with only OK-tm-probe-c" }] }] }),
    });

    const assertLight = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      expectProbeStartRequested: true,
      forbidProbeWindow: true,
      maxDistinctProbeModelsPerEngine: 1,
      forbidProbeModels: ["gpt-6.3-astra", "claude-fable-5-2", "gemini-4-carbon"],
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(assertLight.ok, true, assertLight.detail);

    // Sending a flagship model must trip both maxDistinctProbeModelsPerEngine and forbidProbeModels
    await fetch(`${base1}/v1/responses`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gpt-6.3-astra", input: "Reply with only OK-tm-probe-d" }),
    });
    const assertFlagshipFail = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      maxDistinctProbeModelsPerEngine: 1,
      forbidProbeModels: ["gpt-6.3-astra"],
    }, ctx);
    assert.equal(assertFlagshipFail.ok, false);
    assert.match(assertFlagshipFail.detail, /gpt-6\.3-astra/);

    // Verify autorun_result_assert expectMaxProbes
    const receiptPath = path.join(root, "autorun-max-probes.json");
    await fs.writeFile(
      receiptPath,
      JSON.stringify({
        ready: true,
        outcome: "ready",
        rows: [
          { id: "codex", status: "ready", modelProbes: [{ model: "gpt-6.2-sol", ok: true }] },
          { id: "claude", status: "ready", modelProbes: [{ model: "claude-haiku-5-5", ok: true }] },
          { id: "agy", status: "ready", modelProbes: [{ model: "gemini-4-hydrogen", ok: true }] },
        ],
      }),
      "utf8"
    );
    ctx.autorunResultPath = receiptPath;
    const maxOk = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectOutcome: "ready",
      expectMinProbes: 3,
      expectMaxProbes: 3,
    }, ctx);
    assert.equal(maxOk.ok, true, maxOk.detail);
    const maxFail = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectMaxProbes: 2,
    }, ctx);
    assert.equal(maxFail.ok, false);

    // 2. clientConstraints + /probe/extend active + expectProbeHeaderEngines
    const gw2 = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      clientConstraints: {
        claude: { minVersion: "2.1.300", maxVersion: "2.9.999" },
      },
    }, ctx);
    assert.equal(gw2.ok, true, gw2.detail);
    const base2 = ctx.mockGateway.url;

    const cfgJson = await (await fetch(`${base2}/api/installer/config`)).json();
    assert.equal(cfgJson.clientConstraints.claude.minVersion, "2.1.300");

    const open2 = await (
      await fetch(`${base2}/api/installer/probe/start`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ models: ["gpt-6.3-astra"] }),
      })
    ).json();
    assert.equal(open2.eligible, true);
    const extActive = await (
      await fetch(`${base2}/api/installer/probe/extend`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ sessionId: open2.sessionId }),
      })
    ).json();
    assert.equal(extActive.extended, true);

    await fetch(`${base2}/v1/responses`, {
      method: "POST",
      headers: { "content-type": "application/json", "X-TM-Install-Probe": open2.nonce },
      body: JSON.stringify({ model: "gpt-6.3-astra", input: `Reply with only OK-${open2.nonce}` }),
    });
    await fetch(`${base2}/v1/messages`, {
      method: "POST",
      headers: { "content-type": "application/json", "X-TM-Install-Probe": open2.nonce },
      body: JSON.stringify({ model: "claude-haiku-5-5", messages: [{ role: "user", content: `Reply with only OK-${open2.nonce}` }] }),
    });
    await fetch(`${base2}/api/installer/probe/finish`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ sessionId: open2.sessionId }),
    });

    const hdrOk = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      expectProbeWindow: true,
      expectProbeHeaderEngines: ["codex", "claude"],
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(hdrOk.ok, true, hdrOk.detail);

    // 3. agy_upstream_tool_schema_error returns HTTP 200 toolbox error & keeps doctorCalls == 0
    const gw3 = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "agy_upstream_tool_schema_error",
      mockSite: true,
    }, ctx);
    assert.equal(gw3.ok, true, gw3.detail);
    const base3 = ctx.mockGateway.url;

    const agyProbeResp = await (
      await fetch(`${base3}/v1beta/models/gemini-4-carbon:generateContent`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ contents: [{ role: "user", parts: [{ text: "Reply with only OK-tmprobe-1" }] }] }),
      })
    ).json();
    const agyText = agyProbeResp.candidates?.[0]?.content?.parts?.[0]?.text || "";
    assert.match(agyText, /agent executor error: building toolbox:/);

    // Non-doctor auxiliary request must not falsely increment doctorCalls
    await fetch(`${base3}/v1/messages`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "claude-haiku-5-5", messages: [{ role: "user", content: "warmup" }] }),
    });
    const noDocOk = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      maxDoctorCalls: 0,
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(noDocOk.ok, true, noDocOk.detail);

    // A genuine doctor prompt must increment doctorCalls and fail maxDoctorCalls=0
    await fetch(`${base3}/v1/responses`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gpt-6.3-astra", input: "AI 兜底自愈引擎 fault-context.json" }),
    });
    const docFail = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      maxDoctorCalls: 0,
    }, ctx);
    assert.equal(docFail.ok, false);

    // 4. place_shadow_cli_on_path with persistInUserShell=true stays isolated & restores cleanly
    const snap = await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: ["$MANAGED_BIN_DIR"],
      includeUserPath: true,
    }, ctx);
    assert.equal(snap.ok, true, snap.detail);
    const shadowRes = await runBlock("setup", {
      block: "place_shadow_cli_on_path",
      binaryName: "claude",
      fakeVersion: "2.1.100 (Claude Code)",
      persistInUserShell: true,
    }, ctx);
    assert.equal(shadowRes.ok, true, shadowRes.detail);
    const primaryUnixProfile = ctx.isMacOS ? ".zshrc" : ".bashrc";
    if (!ctx.isWindows) {
      const profileContent = await fs.readFile(path.join(ctx.homeDir, primaryUnixProfile), "utf8");
      assert.match(profileContent, /^export PATH=".*tm-rd-shadow-/);
    }

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
    if (!ctx.isWindows) {
      assert.equal(existsSync(path.join(ctx.homeDir, primaryUnixProfile)), false);
    }
  } finally {
    await cleanup();
  }
});

test("云端挤水分加固：真实损坏缓存替换、二次重装零流量、量化报告载荷断言、expectAction 与诚实报告边界", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. Prepare realistic thin export dir with real sha256 & filename
    const thinExportDir = path.join(root, "thin-export");
    const targetKey = `${ctx.platform}-${process.arch === "arm64" ? "arm64" : "x64"}`;
    const targetDir = path.join(thinExportDir, targetKey);
    await fs.mkdir(targetDir, { recursive: true });
    const goodPayload = Buffer.from("REAL_CLAUDE_BINARY_PAYLOAD_VERIFIED\n");
    const goodSha = createHash("sha256").update(goodPayload).digest("hex");
    await fs.writeFile(path.join(targetDir, "claude-good.bin"), goodPayload);
    await fs.writeFile(
      path.join(targetDir, "target-components.json"),
      JSON.stringify({
        target: targetKey,
        components: {
          claude: {
            version: "2.1.337",
            filename: ctx.isWindows ? "claude.exe" : "claude",
            assetName: "claude-good.bin",
            sha256: goodSha,
            size: goodPayload.length,
            compression: "none",
            compressedSha256: goodSha,
            compressedSize: goodPayload.length,
          },
        },
      }),
      "utf8"
    );

    // 2. executeSingleCase with repeatRuns=2 + repeatResetPaths + mock_download_assert
    const binFile = path.join(root, "managed-bin", ctx.isWindows ? "claude.exe" : "claude");
    const c05Case = {
      schemaVersion: 1,
      id: "C99-real-cache-repeat",
      title: "损坏缓存替换与二次重装零流量验证",
      scene: "C-网络与系统",
      tier: "device-core",
      status: "active",
      platforms: ["windows", "macos", "linux"],
      alwaysRunOnRelease: false,
      cloudAuto: true,
      watchPaths: ["src-tauri/src/bundle/downloader.rs"],
      setup: [
        { block: "snapshot_home_paths", paths: ["$MANAGED_BIN_DIR"] },
        { block: "isolate_component_cache", preloadCorrupt: true, components: ["claude"] },
        { block: "start_mock_download_origin", mode: "cos_timeout_fallback_upstream" },
      ],
      action: {
        mode: "autorun",
        repeatRuns: 2,
        repeatResetPaths: ["$MANAGED_BIN_DIR/claude$EXE"],
        steps: ["两轮模拟薄包安装"],
      },
      verifyAuto: [
        { block: "autorun_result_assert", expectOutcome: "ready", expectAction: "install" },
        {
          block: "mock_download_assert",
          minFallbackHits: 1,
          expectCorruptCacheReplaced: true,
          expectZeroAssetDownloadsOnRepeat: true,
        },
      ],
      verifyManual: ["真机核对下载速度"],
      cleanup: [{ block: "restore_home_snapshot" }],
    };

    const runIndices: number[] = [];
    const repeatRes = await executeSingleCase(c05Case, {
      cloudMode: true,
      nonInteractive: true,
      componentsDir: thinExportDir,
      contextOptions: {
        homeDir: path.join(root, "home-c99"),
        managedBinDir: path.join(root, "managed-bin"),
        appLogFile: path.join(root, "logs-c99", "setup.log"),
        tmpDir: root,
      },
      actionRunner: async (_c, runCtx, runIndex) => {
        runIndices.push(runIndex);
        const cacheEntry = runCtx.preloadedCorruptFiles[0];
        assert.ok(cacheEntry, "应按真实 <sha256>/<filename> 预埋损坏缓存");
        if (runIndex === 1) {
          // Simulate primary COS 504 -> fallback 200 -> replacing corrupt cache with valid file
          const metaResp = await (
            await fetch(`${runCtx.childEnv.TOKEN_MATRIX_DOWNLOAD_BASE_URL}/api/downloads/components/${targetKey}`)
          ).json();
          const primaryResp = await fetch(metaResp.components.claude.urls[0]);
          assert.equal(primaryResp.status, 504);
          const fallbackResp = await fetch(metaResp.components.claude.urls[1]);
          assert.equal(fallbackResp.status, 200);
          const bytes = Buffer.from(await fallbackResp.arrayBuffer());
          await fs.writeFile(cacheEntry.path, bytes);
          await fs.writeFile(binFile, bytes);
        } else {
          // Run 2: repeatResetPaths deleted installed binary; must read from cache with 0 HTTP /assets/ hits
          assert.equal(existsSync(binFile), false, "第 2 轮前 repeatResetPaths 应已删除旧二进制");
          const cachedBytes = await fs.readFile(cacheEntry.path);
          await fs.writeFile(binFile, cachedBytes);
        }
        const outJson = path.join(root, `c99-autorun-${runIndex}.json`);
        await fs.writeFile(
          outJson,
          JSON.stringify({ ready: true, action: "install", rows: [{ id: "claude", status: "ready" }] }),
          "utf8"
        );
        runCtx.autorunResultPath = outJson;
        return { ok: true, detail: `simulated run ${runIndex}` };
      },
      logger: () => {},
    });

    assert.deepEqual(runIndices, [1, 2]);
    assert.equal(repeatRes.passed, true, JSON.stringify(repeatRes, null, 2));

    // Cloud report must declare coverage boundary & label pending manual checks honestly
    const cloudReport = renderRunReportMarkdown([repeatRes], { cloudMode: true });
    assert.match(cloudReport, /覆盖边界声明/);
    assert.match(cloudReport, /待真机\(1\)/);
    assert.match(cloudReport, /另有 1 项人工核对未执行/);

    // 3. mock_download_assert must FAIL when corrupt cache was never replaced or repeat run downloads again
    ctx.componentsDir = thinExportDir;
    await runBlock("setup", {
      block: "isolate_component_cache",
      preloadCorrupt: true,
      components: ["claude"],
    }, ctx);
    await runBlock("setup", {
      block: "start_mock_download_origin",
      mode: "cos_timeout_fallback_upstream",
    }, ctx);
    ctx.mockDownloadOrigin.state.completedRuns = 2;
    ctx.mockDownloadOrigin.state.assetHitsAfterFirstRun = 1;
    ctx.mockDownloadOrigin.state.assetDownloadHits = 2;
    const dlFail = await runBlock("verifyAuto", {
      block: "mock_download_assert",
      minFallbackHits: 1,
      expectCorruptCacheReplaced: true,
      expectZeroAssetDownloadsOnRepeat: true,
    }, ctx);
    assert.equal(dlFail.ok, false);
    assert.match(dlFail.detail, /fallbackHits=0/);
    assert.match(dlFail.detail, /损坏占位字节/);
    assert.match(dlFail.detail, /第 2 轮安装仍产生了 1 次/);

    // 4. mock_gateway_assert whenMockActive & report payload validation + secret leak guard
    ctx.mockGateway = null;
    ctx.cloudMode = false;
    const skipNonCloud = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      whenMockActive: true,
      minReports: 1,
    }, ctx);
    assert.equal(skipNonCloud.ok, true);
    assert.equal(skipNonCloud.skipped, true);

    ctx.cloudMode = true;
    const failCloudNoMock = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      whenMockActive: true,
      minReports: 1,
    }, ctx);
    assert.equal(failCloudNoMock.ok, false);

    await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
    }, ctx);
    const gwUrl = ctx.mockGateway.url;

    const noReportFail = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minReports: 1,
      expectReportOutcome: "success",
    }, ctx);
    assert.equal(noReportFail.ok, false);

    await fetch(`${gwUrl}/api/installer/reports`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        reportKey: "00000000-0000-4000-8000-000000000002",
        appVersion: "0.5.4",
        outcome: "success",
        aiFallback: true,
        device: { os: "macos", arch: "arm64" },
        components: [
          { id: "claude", modelProbes: [{ model: "claude-sonnet-5-5", ok: true }] },
          { id: "codex", modelProbes: [{ model: "gpt-6.3-astra", ok: true }] },
          { id: "agy", modelProbes: [{ model: "gemini-4-neon", ok: true }] },
        ],
        aiTasks: [],
        summary: "ok",
      }),
    });
    const reportOk = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minReports: 1,
      expectReportOutcome: "success",
      expectReportMinProbes: 3,
      expectReportAiFallback: true,
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(reportOk.ok, true, reportOk.detail);

    // 5. autorun_result_assert expectAction mismatch & failed component diagnostic detail
    const badActionJson = path.join(root, "bad-action.json");
    await fs.writeFile(
      badActionJson,
      JSON.stringify({
        ready: false,
        action: "install",
        error: "agy probe failed",
        rows: [
          {
            id: "agy",
            status: "failed",
            detail: "Antigravity 模型连接验证超时",
            gates: [{ gate: "probe", ok: false, code: "probe_timeout", message: "timeout 75s" }],
            modelProbes: [{ model: "gemini-4-neon", ok: false, error: "timeout" }],
          },
        ],
      }),
      "utf8"
    );
    ctx.autorunResultPath = badActionJson;
    const actionMismatch = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectAction: "repair:claude",
      expectComponents: { agy: "ready" },
    }, ctx);
    assert.equal(actionMismatch.ok, false);
    assert.match(actionMismatch.detail, /repair:claude/);
    assert.match(actionMismatch.detail, /probe_timeout/);
    assert.match(actionMismatch.detail, /gemini-4-neon:timeout/);
    assert.match(actionMismatch.detail, /autorunError=agy probe failed/);

    // 6. removePathWithRetry recovers from transient Windows ENOTEMPTY/EBUSY
    let rmAttempts = 0;
    await removePathWithRetry(path.join(root, "transient-lock"), true, {
      delaysMs: [5, 5, 5],
      skipClearReadonly: true,
      rmImpl: async () => {
        rmAttempts += 1;
        if (rmAttempts === 1) {
          const e = new Error("ENOTEMPTY: directory not empty") as NodeJS.ErrnoException;
          e.code = "ENOTEMPTY";
          throw e;
        }
        if (rmAttempts === 2) {
          const e = new Error("EBUSY: resource busy") as NodeJS.ErrnoException;
          e.code = "EBUSY";
          throw e;
        }
      },
    });
    assert.equal(rmAttempts, 3);

    const diagnosticDir = path.join(root, "diagnostic-dir");
    await fs.mkdir(diagnosticDir, { recursive: true });
    await fs.writeFile(path.join(diagnosticDir, "leftover.exe"), "locked", "utf8");
    await assert.rejects(
      () =>
        removePathWithRetry(diagnosticDir, true, {
          delaysMs: [],
          skipClearReadonly: true,
          rmImpl: async () => {
            const e = new Error("ENOTEMPTY: directory not empty") as NodeJS.ErrnoException;
            e.code = "ENOTEMPTY";
            throw e;
          },
        }),
      /清理时仍存在 1 项: file:leftover\.exe/
    );
    await fs.rm(diagnosticDir, { recursive: true, force: true });

    const processCleanup = terminateManagedProcesses({
      isWindows: true,
      cloudMode: true,
      managedBinDir: path.join(root, "managed-bin"),
      codexBinDir: path.join(root, "codex-bin"),
      terminateManagedProcessesImpl: (roots) => {
        assert.deepEqual(roots, [
          path.join(root, "managed-bin"),
          path.join(root, "codex-bin"),
        ]);
        return { ok: true, killedCount: 2, detail: "模拟终止 2 个进程" };
      },
    });
    assert.equal(processCleanup.ok, true);
    assert.equal(processCleanup.killedCount, 2);

    let cpAttempts = 0;
    await copyDirWithRetry(path.join(root, "src-dir"), path.join(root, "dst-dir"), true, {
      delaysMs: [5, 5],
      cpImpl: () => {
        cpAttempts += 1;
        if (cpAttempts === 1) {
          const e = new Error("ENOENT: transient file vanished mid-copy") as NodeJS.ErrnoException;
          e.code = "ENOENT";
          throw e;
        }
      },
    });
    assert.equal(cpAttempts, 2);

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("执行器防假阳性与新积木能力：无 executable 拒跑判败、exit(0)+ready=false 必拦截、目录软链还原及更新/AI 修复路由", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. autorun 用例未传 --executable 且无 actionRunner 时必须直接判失败（严禁静默跳过判绿）
    const autoCase = {
      schemaVersion: 1,
      id: "A98-no-exe-must-fail",
      title: "未提供 executable 时必须拒绝静默判绿",
      scene: "A-新用户",
      tier: "device-core",
      status: "active",
      platforms: ["windows", "macos", "linux"],
      alwaysRunOnRelease: false,
      cloudAuto: true,
      watchPaths: ["src-tauri/src/lib.rs"],
      setup: [{ block: "snapshot_home_paths", paths: ["~/.claude"] }],
      action: { mode: "autorun", steps: ["自动拉起"] },
      verifyAuto: [],
      cleanup: [{ block: "restore_home_snapshot" }],
    };
    const noExeRes = await executeSingleCase(autoCase, {
      cloudMode: true,
      nonInteractive: true,
      executable: "",
      contextOptions: {
        homeDir: path.join(root, "home-noexe"),
        managedBinDir: path.join(root, "bin-noexe"),
        appLogFile: path.join(root, "logs-noexe", "setup.log"),
        tmpDir: root,
      },
      logger: () => {},
    });
    assert.equal(noExeRes.passed, false, "未传 --executable 时绝不能假阳性 PASS");
    assert.match(noExeRes.actionResult.detail, /未提供 --executable/);

    // 2. 真实子进程 exit(0) 但输出 ready=false 时，即便未写 autorun_result_assert 也必须被框架级兜底判败
    if (!ctx.isWindows) {
      const fakeExe = path.join(root, "fake-installer-fail-exit0.sh");
      await fs.writeFile(
        fakeExe,
        '#!/bin/sh\ncat > "$MATRIX_SETUP_AUTORUN_RESULT" <<\'EOF\'\n{"ready":false,"action":"install","actionOk":false,"error":"probe failed"}\nEOF\nexit 0\n',
        "utf8"
      );
      await fs.chmod(fakeExe, 0o755);
      const exit0FailRes = await executeSingleCase(autoCase, {
        cloudMode: true,
        nonInteractive: true,
        executable: fakeExe,
        contextOptions: {
          homeDir: path.join(root, "home-exit0"),
          managedBinDir: path.join(root, "bin-exit0"),
          appLogFile: path.join(root, "logs-exit0", "setup.log"),
          tmpDir: root,
        },
        logger: () => {},
      });
      assert.equal(exit0FailRes.passed, false, "exit(0) 但 ready=false 时框架必须拦截判败");
      assert.match(exit0FailRes.actionResult.detail, /autorun 内部未就绪/);
    }

    // 3. 目录软链 / Windows Junction 快照与还原 + file_exists glob 通配匹配
    const targetReleaseDir = path.join(ctx.homeDir, ".codex", "packages", "standalone", "releases", "0.177.4");
    const currentLinkDir = path.join(ctx.homeDir, ".codex", "packages", "standalone", "current");
    await fs.mkdir(targetReleaseDir, { recursive: true });
    await fs.writeFile(path.join(targetReleaseDir, "codex-package.json"), '{"version":"0.177.4"}\n', "utf8");
    await fs.symlink(
      targetReleaseDir,
      currentLinkDir,
      ctx.isWindows ? "junction" : "dir"
    );

    const snapDirLink = await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: [currentLinkDir],
    }, ctx);
    assert.equal(snapDirLink.ok, true, snapDirLink.detail);
    await fs.rm(currentLinkDir, { recursive: true, force: true });
    assert.equal(existsSync(currentLinkDir), false);

    const restoreDirLink = await runBlock("cleanup", {
      block: "restore_home_snapshot",
    }, ctx);
    assert.equal(restoreDirLink.ok, true, restoreDirLink.detail);
    assert.equal((await fs.lstat(currentLinkDir)).isSymbolicLink(), true);
    assert.equal((await fs.stat(currentLinkDir)).isDirectory(), true, "还原后的目录联接必须仍可作为目录正常访问");

    await fs.writeFile(path.join(ctx.managedBinDir, "claude.old.1700000001.exe"), "retired", "utf8");
    const globHit = await runBlock("verifyAuto", {
      block: "file_exists",
      path: "$MANAGED_BIN_DIR",
      glob: "claude.old.*.exe",
    }, ctx);
    assert.equal(globHit.ok, true, globHit.detail);
    const globMiss = await runBlock("verifyAuto", {
      block: "file_exists",
      path: "$MANAGED_BIN_DIR",
      glob: "nonexistent.old.*.exe",
    }, ctx);
    assert.equal(globMiss.ok, false);

    // 4. Mock 官网 GET /api/downloads + doctor_heal_claude_config 磁盘修复 + 截图多模态计数 + 反馈断言
    await runBlock("setup", {
      block: "write_file",
      path: "~/.claude/settings.json",
      fixture: "claude-litellm-dirty.json",
    }, ctx);
    await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "doctor_heal_claude_config",
      mockSite: true,
      mockUpdateVersion: "9.8.7",
    }, ctx);
    const gwBase = ctx.mockGateway.url;

    const dlResp = await (await fetch(`${gwBase}/api/downloads`)).json();
    assert.equal(dlResp.clients[0].id, "matrix-setup");
    assert.equal(dlResp.clients[0].version, "9.8.7");

    await fetch(`${gwBase}/v1/feedback`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ description: "E2E sanitized feedback check" }),
    });

    const healResp = await fetch(`${gwBase}/v1/responses`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer sk-tm-mock-test-key-clean",
      },
      body: JSON.stringify({
        model: "gpt-6.3-astra",
        input: [
          { type: "input_text", text: "REPAIR_SKILL: fix ~/.claude/settings.json" },
          { type: "input_image", image_url: "data:image/png;base64,iVBORw0KGgo=" },
        ],
      }),
    });
    assert.equal(healResp.status, 200);

    const cleanClaudeCheck = await runBlock("verifyAuto", {
      block: "json_keys_absent",
      path: "~/.claude/settings.json",
      keys: ["model", "env.ANTHROPIC_MODEL"],
    }, ctx);
    assert.equal(cleanClaudeCheck.ok, true, cleanClaudeCheck.detail);

    const tiersClaudeCheck = await runBlock("verifyAuto", {
      block: "json_keys_present",
      path: "~/.claude/settings.json",
      keys: ["theme", "env.ANTHROPIC_DEFAULT_OPUS_MODEL", "env.ANTHROPIC_DEFAULT_SONNET_MODEL"],
    }, ctx);
    assert.equal(tiersClaudeCheck.ok, true, tiersClaudeCheck.detail);

    const gwExtAssert = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minDownloadsChecks: 1,
      minFeedbacks: 1,
      minDoctorCalls: 1,
      minDoctorImageRequests: 1,
      forbidProbeWindow: true,
    }, ctx);
    assert.equal(gwExtAssert.ok, true, gwExtAssert.detail);

    const receiptAll = path.join(root, "autorun-ext.json");
    await fs.writeFile(
      receiptAll,
      JSON.stringify({
        ready: true,
        action: "repair:claude",
        repairResult: { ok: true },
        updateInfo: { hasUpdate: true, latestVersion: "9.8.7" },
        feedbackReceiptId: "550e8400-e29b-41d4-a716-446655440000",
        rows: [],
      }),
      "utf8"
    );
    ctx.autorunResultPath = receiptAll;
    const arExtOk = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectReady: true,
      expectRepairOk: true,
      expectHasUpdate: true,
      expectLatestVersion: "9.8.7",
      expectFeedbackReceiptUuid: true,
    }, ctx);
    assert.equal(arExtOk.ok, true, arExtOk.detail);

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("COS 302 禁 HEAD 断流模拟下载源与 AI 二进制重解析 Mock 积木（B15/D07/C06 支撑）", async () => {
  const { root, ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. 验证 place_shadow_cli_on_path 的 copyNodeExecutable + stashManagedCopy 以及 doctor_heal_claude_binary_re_resolve
    const exeName = ctx.isWindows ? "claude.exe" : "claude";
    const managedClaude = path.join(ctx.managedBinDir, exeName);
    await fs.writeFile(managedClaude, "real-official-claude-payload", "utf8");

    const shadowRes = await runBlock("setup", {
      block: "place_shadow_cli_on_path",
      binaryName: "claude",
      copyNodeExecutable: true,
      stashManagedCopy: true,
      persistInUserShell: false,
    }, ctx);
    assert.equal(shadowRes.ok, true, shadowRes.detail);
    assert.equal(existsSync(managedClaude), false, "stashManagedCopy 应先移除受管原文件");
    assert.ok(ctx.stashedManagedBinaries?.claude && existsSync(ctx.stashedManagedBinaries.claude));

    // 1b. 验证 place_shadow_cli_on_path 的 probeErrorText（--version 返回高版本，非 --version 返回上游版本拒收报错）
    const probeErrShadow = await runBlock("setup", {
      block: "place_shadow_cli_on_path",
      binaryName: "claude",
      fakeVersion: "2.1.295 (Claude Code)",
      probeErrorText:
        'API Error: 400 {"type":"error","error":{"type":"invalid_request_error","message":"Claude Code 2.1.295 does not support this model; version 2.1.330 or newer is required."}}',
      persistInUserShell: false,
    }, ctx);
    assert.equal(probeErrShadow.ok, true, probeErrShadow.detail);
    const probeShadowDir = ctx.prependPathDirs[ctx.prependPathDirs.length - 1];
    const probeShadowBin = path.join(probeShadowDir, ctx.isWindows ? "claude.cmd" : "claude");
    const verRun = spawnSync(probeShadowBin, ["--version"], {
      encoding: "utf8",
      shell: ctx.isWindows,
    });
    assert.equal(verRun.status, 0);
    assert.ok(verRun.stdout.includes("2.1.295"));
    const failRun = spawnSync(probeShadowBin, ["-p", "ping"], {
      encoding: "utf8",
      shell: ctx.isWindows,
    });
    assert.equal(failRun.status, 1);
    assert.ok(failRun.stderr.includes("version 2.1.330 or newer is required"));

    const gwRes = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "doctor_heal_claude_binary_re_resolve",
      mockSite: true,
    }, ctx);
    assert.equal(gwRes.ok, true, gwRes.detail);

    const healResp = await fetch(`${ctx.mockGateway.url}/v1/responses`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        model: "gpt-6.3-astra",
        input: "FaultContext: verify_probe failed on external binary",
      }),
    });
    assert.equal(healResp.status, 200);
    assert.equal(await fs.readFile(managedClaude, "utf8"), "real-official-claude-payload");

    // 上报包含刷新后元数据的报告并校验 expectReportComponentMeta
    await fetch(`${ctx.mockGateway.url}/api/installer/reports`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        reportKey: "00000000-0000-4000-8000-000000000009",
        appVersion: "0.5.11",
        outcome: "success",
        aiFallback: true,
        device: { os: "macos", arch: "arm64" },
        components: [
          {
            id: "claude",
            version: "2.1.334",
            installMethod: "official_native",
            gates: [{ gate: "probe", ok: true, healedByAi: true }],
          },
        ],
        aiTasks: [],
      }),
    });

    const metaOk = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minDoctorCalls: 1,
      minReports: 1,
      expectReportOutcome: "success",
      expectReportAiFallback: true,
      expectReportComponentMeta: {
        claude: {
          installMethod: "official_native",
          versionNot: "1.0.103",
          probeOk: true,
          probeHealedByAi: true,
        },
      },
    }, ctx);
    assert.equal(metaOk.ok, true, metaOk.detail);

    // 2. 验证 start_mock_download_origin 的 cos_head_blocked_and_stream_drop 模式
    const fakeCompDir = path.join(root, "fake-thin-comp");
    const targetKey = `${ctx.platform}-${process.arch === "arm64" ? "arm64" : "x64"}`;
    const targetSub = path.join(fakeCompDir, targetKey);
    await fs.mkdir(targetSub, { recursive: true });
    const bigPayload = Buffer.alloc(200 * 1024, 0x42);
    const bigAsset = "claude.bin";
    await fs.writeFile(path.join(targetSub, bigAsset), bigPayload);
    const bigSha = createHash("sha256").update(bigPayload).digest("hex");
    await fs.writeFile(
      path.join(targetSub, "target-components.json"),
      JSON.stringify({
        target: targetKey,
        components: {
          claude: {
            version: "2.1.334",
            filename: "claude.bin",
            assetName: bigAsset,
            sha256: bigSha,
            size: bigPayload.length,
            compression: "none",
            compressedSha256: bigSha,
            compressedSize: bigPayload.length,
          },
        },
      }),
      "utf8"
    );

    const dlRes = await runBlock("setup", {
      block: "start_mock_download_origin",
      mode: "cos_head_blocked_and_stream_drop",
      componentsDir: fakeCompDir,
    }, ctx);
    assert.equal(dlRes.ok, true, dlRes.detail);

    // GET Range: bytes=0-0 经 302 跳转至 /cos 应返回 206 且零 HEAD
    const probeResp = await fetch(
      `${ctx.mockDownloadOrigin.url}/api/downloads/component/${encodeURIComponent(targetKey)}/claude`,
      { headers: { range: "bytes=0-0" } }
    );
    assert.equal(probeResp.status, 206);
    assert.equal(probeResp.headers.get("content-range"), `bytes 0-0/${bigPayload.length}`);
    await probeResp.arrayBuffer();

    // 首次大 Range 切片主动断流，第二次应完整返回
    let sawDrop = false;
    try {
      const r1 = await fetch(
        `${ctx.mockDownloadOrigin.url}/api/downloads/component/${encodeURIComponent(targetKey)}/claude`,
        { headers: { range: `bytes=0-${bigPayload.length - 1}` } }
      );
      await r1.arrayBuffer();
    } catch {
      sawDrop = true;
    }
    assert.equal(sawDrop, true, "首个 >64KiB Range 请求应触发中途断流模拟");

    const r2 = await fetch(
      `${ctx.mockDownloadOrigin.url}/api/downloads/component/${encodeURIComponent(targetKey)}/claude`,
      { headers: { range: `bytes=0-${bigPayload.length - 1}` } }
    );
    assert.equal(r2.status, 206);
    const fullBuf = Buffer.from(await r2.arrayBuffer());
    assert.equal(fullBuf.length, bigPayload.length);

    const dlAssert = await runBlock("verifyAuto", {
      block: "mock_download_assert",
      minRangeRequests: 3,
      maxHeadHits: 0,
      minStreamDropsRecovered: 1,
    }, ctx);
    assert.equal(dlAssert.ok, true, dlAssert.detail);

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("Mock 官网路由：/api/installer/balance（含 no-balance 分流）与 /api/plugin/oauth/exchange-installer 换发与断言", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. 达标账号（full）：balance eligible=true，exchange-installer 返回合法 tmo_mock_ 只读凭据
    const startFull = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "full",
    }, ctx);
    assert.equal(startFull.ok, true, startFull.detail);
    const base = ctx.childEnv.TOKEN_MATRIX_SITE_URL;

    const balRes = await fetch(`${base}/api/installer/balance`, {
      headers: { authorization: "Bearer sk-mock-test-key-0001" },
    });
    assert.equal(balRes.status, 200);
    const balJson = await balRes.json();
    assert.equal(balJson.eligible, true);
    assert.ok(balJson.balanceE4 >= balJson.minInstallE4);

    const exRes = await fetch(`${base}/api/plugin/oauth/exchange-installer`, {
      method: "POST",
      headers: {
        authorization: "Bearer sk-mock-test-key-0001",
        "content-type": "application/json",
      },
      body: JSON.stringify({ clientId: "orca-wallet", deviceLabel: "darwin-arm64" }),
    });
    assert.equal(exRes.status, 200);
    const exJson = await exRes.json();
    assert.match(exJson.accessToken, /^tmo_mock_/);
    assert.equal(exJson.scope, "wallet:read");
    assert.equal(exJson.tokenType, "Bearer");

    // 默认未配置 mockWalletRelease 时，/api/downloads/orca-wallet/latest 与 /bundle/:version 应返回 404 回退并记录指标
    const walletLatest404 = await fetch(`${base}/api/downloads/orca-wallet/latest`);
    assert.equal(walletLatest404.status, 404);
    const walletBundle404 = await fetch(`${base}/api/downloads/orca-wallet/bundle/1.2.0`);
    assert.equal(walletBundle404.status, 404);

    const okAssert = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minBalanceChecks: 1,
      minPluginTokenExchanges: 1,
      minWalletLatestChecks: 1,
      minWalletBundleHits: 1,
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(okAssert.ok, true, okAssert.detail);

    // 1b. 配置 mockWalletRelease 时，/api/downloads/orca-wallet/latest 与 /bundle/:version 返回自定义载荷
    const sampleGz = Buffer.from([0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
    const startWallet = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      mockWalletRelease: {
        version: "1.2.0",
        minOrca: "1.4.300",
        sha256: "a".repeat(64),
        size: sampleGz.length,
        signatureKeyId: "k1",
        signature: "AAAA",
        bundleBase64: sampleGz.toString("base64"),
      },
    }, ctx);
    assert.equal(startWallet.ok, true, startWallet.detail);
    const walletBase = ctx.childEnv.TOKEN_MATRIX_SITE_URL;
    const latestOk = await fetch(`${walletBase}/api/downloads/orca-wallet/latest`);
    assert.equal(latestOk.status, 200);
    const latestJson = await latestOk.json();
    assert.equal(latestJson.version, "1.2.0");
    assert.equal(latestJson.downloadUrl, `${walletBase}/api/downloads/orca-wallet/bundle/1.2.0`);
    const bundleOk = await fetch(latestJson.downloadUrl);
    assert.equal(bundleOk.status, 200);
    assert.deepEqual(Buffer.from(await bundleOk.arrayBuffer()), sampleGz);

    // 2. 无余额账号（no-balance）：balance 返回 eligible=false
    const startNoBal = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "no-balance",
    }, ctx);
    assert.equal(startNoBal.ok, true, startNoBal.detail);
    const noBalRes = await fetch(`${ctx.childEnv.TOKEN_MATRIX_SITE_URL}/api/installer/balance`);
    assert.equal(noBalRes.status, 200);
    const noBalJson = await noBalRes.json();
    assert.equal(noBalJson.eligible, false);
    assert.equal(noBalJson.balanceE4, 0);

    // E04：非计费反馈可受理，但不能因此放开普通安装。
    const site = ctx.childEnv.TOKEN_MATRIX_SITE_URL;
    const deliver = (key: string) => fetch(`${site}/v1/feedback`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: "Bearer " + key },
      body: JSON.stringify({ categories: ["其他"], description: "synthetic" }),
    });
    assert.equal((await deliver("fixture-other")).status, 403);
    const login = await fetch(`${site}/api/auth/login`, {
      method: "POST",
      body: JSON.stringify({
        email: ["fixture", "example.invalid"].join("@"), password: "mock-only", remember: false,
      }),
    });
    const headers = { cookie: login.headers.get("set-cookie")!.split(";")[0] };
    assert.equal((await fetch(`${site}/api/console/home`, { headers })).status, 200);
    const reveal = await fetch(`${site}/api/console/key/reveal`, { headers, method: "POST" });
    const { key } = await reveal.json();
    assert.equal((await deliver(key)).status, 403);
    assert.equal((await fetch(`${site}/api/auth/logout`, { headers, method: "POST" })).status, 200);
    assert.equal((await deliver("fixture-other")).status, 403);
    const receipt = await deliver(key);
    assert.equal(receipt.status, 201);
    assert.match((await receipt.json()).id, /^[0-9a-f-]{36}$/i);
    const zero = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minBalanceChecks: 1,
      minFeedbacks: 1,
      maxDoctorCalls: 0,
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(zero.ok, true, zero.detail);

    // 3. 纯订阅 ¥0 余额账号（subscription-only）：balanceE4=0 但 eligible=true 且带订阅元数据
    const startSubOnly = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "subscription-only",
    }, ctx);
    assert.equal(startSubOnly.ok, true, startSubOnly.detail);
    const subOnlyRes = await fetch(`${ctx.childEnv.TOKEN_MATRIX_SITE_URL}/api/installer/balance`);
    assert.equal(subOnlyRes.status, 200);
    const subOnlyJson = await subOnlyRes.json();
    assert.equal(subOnlyJson.eligible, true);
    assert.equal(subOnlyJson.balanceE4, 0);
    assert.equal(subOnlyJson.eligibilitySource, "subscription");
    assert.equal(subOnlyJson.hasActiveSubscription, true);
    assert.equal(subOnlyJson.subscriptionPlanName, "Pro 订阅");
    assert.equal(subOnlyJson.actionPath, "/console/subscription");

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("create_symlink 与 file_exists 扩展断言（expectSymlink / expectMode / contains）隔离单测", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    await runBlock("setup", {
      block: "snapshot_home_paths",
      paths: ["~/.zshrc", "~/.zprofile"],
    }, ctx);

    const w1 = await runBlock("setup", {
      block: "write_file",
      path: "~/.zshrc",
      content: "# prior conda\nexport PATH=\"$HOME/.local/bin:$PATH\"\n",
    }, ctx);
    assert.equal(w1.ok, true, w1.detail);

    const checkContains = await runBlock("verifyAuto", {
      block: "file_exists",
      path: "~/.zshrc",
      expectSymlink: false,
      contains: ["# prior conda", ".local/bin"],
    }, ctx);
    assert.equal(checkContains.ok, true, checkContains.detail);

    const checkMissingNeedle = await runBlock("verifyAuto", {
      block: "file_exists",
      path: "~/.zshrc",
      contains: ["NON_EXISTENT_NEEDLE"],
    }, ctx);
    assert.equal(checkMissingNeedle.ok, false);

    if (process.platform !== "win32") {
      await runBlock("setup", {
        block: "write_file",
        path: "$TMP_DIR/dotfiles/zprofile",
        content: "# dotfiles zprofile\n",
      }, ctx);
      const sym = await runBlock("setup", {
        block: "create_symlink",
        path: "~/.zprofile",
        target: "$TMP_DIR/dotfiles/zprofile",
      }, ctx);
      assert.equal(sym.ok, true, sym.detail);

      const symAssert = await runBlock("verifyAuto", {
        block: "file_exists",
        path: "~/.zprofile",
        expectSymlink: true,
        contains: ["# dotfiles zprofile"],
      }, ctx);
      assert.equal(symAssert.ok, true, symAssert.detail);

      await runBlock("setup", {
        block: "set_readonly",
        path: "~/.zshrc",
        readonly: true,
      }, ctx);
      const roMode = await runBlock("verifyAuto", {
        block: "file_exists",
        path: "~/.zshrc",
        expectMode: "0444",
      }, ctx);
      assert.equal(roMode.ok, true, roMode.detail);
      const wrongMode = await runBlock("verifyAuto", {
        block: "file_exists",
        path: "~/.zshrc",
        expectMode: "0644",
      }, ctx);
      assert.equal(wrongMode.ok, false);
    }

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("Mock 网关未精简目录开关、walletPlugin 报告断言与 autorun expectErrorContains 隔离单测", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    // 1. unfilteredGatewayCatalog=true：Codex/Claude 发现端点返回 18+ 历史模型，普通 /v1/models 保持精简
    const gwStart = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      unfilteredGatewayCatalog: true,
    }, ctx);
    assert.equal(gwStart.ok, true, gwStart.detail);
    const base = ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL;

    const codexDiscovery = await fetch(`${base}/v1/models?client_version=0.178.0`);
    assert.equal(codexDiscovery.status, 200);
    const codexDoc = await codexDiscovery.json();
    assert.ok(codexDoc.models.length >= 18, `Codex 未精简目录应返回 >=18 项，实际 ${codexDoc.models.length}`);

    const claudeDiscovery = await fetch(`${base}/v1/models?limit=1000`, {
      headers: { "anthropic-version": "2023-06-01" },
    });
    assert.equal(claudeDiscovery.status, 200);
    const claudeDoc = await claudeDiscovery.json();
    assert.ok(claudeDoc.data.length >= 20, `Claude 未精简目录应返回 >=20 项，实际 ${claudeDoc.data.length}`);

    const plainModels = await fetch(`${base}/v1/models`);
    assert.equal(plainModels.status, 200);
    const plainDoc = await plainModels.json();
    assert.ok(plainDoc.data.length <= 12, `普通 /v1/models 应保持精简主推，实际 ${plainDoc.data.length}`);

    // 2. expectReportWalletPlugin & expectWalletLatestCheckWhenThin 断言（正反向）
    ctx.componentsDir = path.join(ctx.tmpDir, "fake-thin-components");
    const reportPost = await fetch(`${base}/api/installer/reports`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        reportKey: "00000000-0000-4000-8000-000000000099",
        appVersion: "0.5.19",
        outcome: "success",
        aiFallback: false,
        device: { os: "macos", arch: "arm64", schemaVersion: 2 },
        walletPlugin: {
          status: "pending_host",
          version: "1.2.0",
          source: "embedded",
          handoffWritten: true,
        },
        components: [],
        aiTasks: [],
      }),
    });
    assert.equal(reportPost.status, 200);

    // 未请求 /api/downloads/orca-wallet/latest 前，expectWalletLatestCheckWhenThin 必须失败
    const missingLatest = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      expectWalletLatestCheckWhenThin: true,
    }, ctx);
    assert.equal(missingLatest.ok, false, "Thin 模式下未调用 /orca-wallet/latest 时应拦截失败");

    const latestResp = await fetch(`${base}/api/downloads/orca-wallet/latest`);
    assert.equal(latestResp.status, 404);

    const wpOk = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      minReports: 1,
      expectWalletLatestCheckWhenThin: true,
      expectReportWalletPlugin: {
        present: true,
        source: "embedded",
        version: "1.2.0",
        handoffWritten: true,
        statusIn: ["installed", "already_ready", "pending_host", "skipped"],
      },
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(wpOk.ok, true, wpOk.detail);

    const wpWrongSource = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      expectReportWalletPlugin: {
        present: true,
        source: "cos",
      },
    }, ctx);
    assert.equal(wpWrongSource.ok, false, "walletPlugin.source 不匹配时应拦截失败");

    // 3. autorun_result_assert.expectErrorContains（正反向）
    const receiptPath = path.join(ctx.tmpDir, "autorun-balance-blocked.json");
    await fs.writeFile(
      receiptPath,
      JSON.stringify({
        ready: false,
        action: "install",
        actionOk: false,
        probeCount: 0,
        rows: [],
        error: "connect_and_plan_key failed: 当前模型钱包余额不足，前往官网充值满 ¥10 后即可继续",
      }),
      "utf8"
    );
    ctx.autorunResultPath = receiptPath;

    const errOk = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectOutcome: "failed",
      expectReady: false,
      expectMaxProbes: 0,
      expectErrorContains: ["余额", "¥10"],
    }, ctx);
    assert.equal(errOk.ok, true, errOk.detail);

    const errMiss = await runBlock("verifyAuto", {
      block: "autorun_result_assert",
      expectOutcome: "failed",
      expectErrorContains: ["余额", "不存在的关键词"],
    }, ctx);
    assert.equal(errMiss.ok, false, "error 缺少预期关键词时应拦截失败");

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("Grok Build 积木全链路：grokbuild 指针、grokConfigDir、带点引号表名 TOML、~/.grok/bin 探测与 Mock SSE sequence_number", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx({ caseId: "grok-blocks" });
  try {
    // 1. seed_ccswitch_db + ccswitch_db_assert 支持 appType=grokbuild 与 customConfigDirs.grok
    const seedRes = await runBlock("setup", {
      block: "seed_ccswitch_db",
      legacyProvider: {
        id: "xai-official",
        appType: "grokbuild",
        name: "xAI Official",
        isCurrent: 1,
        settingsConfig: { config: "" },
      },
      customConfigDirs: {
        grok: "~/custom-grok-dir",
      },
    }, ctx);
    assert.equal(seedRes.ok, true, seedRes.detail);

    const dbCheck = await runBlock("verifyAuto", {
      block: "ccswitch_db_assert",
      appType: "grokbuild",
      expectCurrentId: "xai-official",
      checkSettingsJsonPointer: true,
    }, ctx);
    assert.equal(dbCheck.ok, true, dbCheck.detail);

    const dirCheck = await runBlock("verifyAuto", {
      block: "json_keys_present",
      path: "~/.cc-switch/settings.json",
      keys: ["grokConfigDir", "currentProviderGrokbuild"],
      equals: { currentProviderGrokbuild: "xai-official" },
    }, ctx);
    assert.equal(dirCheck.ok, true, dirCheck.detail);

    // 2. toml_assert 精确解析 [model."grok-4.7"] 带点引号表名
    await runBlock("setup", {
      block: "write_file",
      path: "~/.grok/config.toml",
      content: [
        "[models]",
        'default = "grok-4.7"',
        "",
        '[model."grok-4.7"]',
        'model = "grok-4.7"',
        'base_url = "https://token-matrix.com/v1"',
        'name = "Token Matrix"',
        'api_key = "placeholder-grok-key"',
        'api_backend = "responses"',
        "context_window = 500000",
        "",
      ].join("\n"),
    }, ctx);
    const tomlCheck = await runBlock("verifyAuto", {
      block: "toml_assert",
      path: "~/.grok/config.toml",
      presentKeys: [
        "models.default",
        "model.grok-4.7.base_url",
        "model.grok-4.7.api_backend",
        "model.grok-4.7.context_window",
      ],
      equals: {
        "models.default": "grok-4.7",
        "model.grok-4.7.api_backend": "responses",
        "model.grok-4.7.context_window": 500000,
      },
    }, ctx);
    assert.equal(tomlCheck.ok, true, tomlCheck.detail);

    // 3. cli_version_ok 裸名 "grok" 解析 ~/.grok/bin/grok
    const grokBinDir = path.join(ctx.homeDir, ".grok", "bin");
    await fs.mkdir(grokBinDir, { recursive: true });
    const grokBin = ctx.isWindows
      ? path.join(grokBinDir, "grok.cmd")
      : path.join(grokBinDir, "grok");
    await fs.writeFile(
      grokBin,
      ctx.isWindows
        ? "@echo off\r\necho grok 1.0.122 (6601fc1d2a9d)\r\n"
        : "#!/bin/sh\necho 'grok 1.0.122 (6601fc1d2a9d)'\n",
      "utf8"
    );
    if (!ctx.isWindows) await fs.chmod(grokBin, 0o755);
    const verCheck = await runBlock("verifyAuto", {
      block: "cli_version_ok",
      binary: "grok",
      expectContains: "1.0.122",
    }, ctx);
    assert.equal(verCheck.ok, true, verCheck.detail);

    // 4. Mock 网关返回 probeModels.grok、full/partial 区分 grok，且 /v1/responses SSE 含 sequence_number 并归类为 grok 引擎
    const gw = await runBlock("setup", {
      block: "start_mock_gateway",
      behavior: "probe_ok",
      mockSite: true,
      accountProfile: "full",
    }, ctx);
    assert.equal(gw.ok, true, gw.detail);
    const base = ctx.childEnv.TOKEN_MATRIX_GATEWAY_URL;
    const cfgDoc = await (await fetch(`${base}/api/installer/config`)).json();
    assert.equal(cfgDoc.probeModels.grok[0].id, "grok-4.7");

    const sseResp = await fetch(`${base}/v1/responses`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-grok-client-identifier": "grok-shell",
        "x-tm-install-probe": "tmprobe-grok-0001",
      },
      body: JSON.stringify({
        model: "grok-4.7",
        stream: true,
        input: "Reply with only OK-tmprobe-grok-0001",
      }),
    });
    assert.equal(sseResp.status, 200);
    const sseText = await sseResp.text();
    assert.ok(sseText.includes('"sequence_number":0'), "SSE response.created 必须含 sequence_number");
    assert.ok(sseText.includes('"sequence_number":7'), "SSE response.completed 必须含 sequence_number");
    assert.ok(sseText.includes("OK-tmprobe-grok-0001"));

    const probeCheck = await runBlock("verifyAuto", {
      block: "mock_gateway_assert",
      expectProbeHeaderEngines: ["grok"],
      zeroUpstreamLeak: true,
    }, ctx);
    assert.equal(probeCheck.ok, true, probeCheck.detail);

    await runBlock("cleanup", { block: "restore_home_snapshot" }, ctx);
  } finally {
    await cleanup();
  }
});

test("媒体分页验收必须提示重查并保证重查后无重漏", async () => {
  const ids = Array.from({ length: 9 }, (_, i) => ["xj-test-" + i]);
  const first = { models: ids.slice(0, 8), count: 9, next_page: 2 };
  const again = { models: [["classic"], ...ids.slice(0, 7)], count: 10, next_page: 2 };
  const last = { models: ids.slice(7), count: 10 };
  const replies = (changed: boolean, end = last) => [first, last, again, end].map((data, id) => {
    const isError = changed && id === 1;
    const text = isError ? "请从第 1 页重新 list。" : JSON.stringify(data);
    return JSON.stringify({ id, result: { isError, content: [{ text }] } });
  }).join("\n");
  assert.equal(paginationMatches(replies(true)), true);
  assert.equal(paginationMatches(replies(false)), false);
  assert.equal(paginationMatches(replies(true, { ...last, models: ids.slice(6, 8) })), false);
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    const missing = await runBlock("verifyAuto", { block: "media_pagination_assert" }, ctx);
    assert.equal(missing.ok, false);
  } finally {
    await cleanup();
  }
});

test("tm-media v0.7.0 积木校验 3 工具 Schema 预算、隐藏别名与默认落盘路径", async () => {
  const mkLines = (tools: string[], outputPath: string) => [
    { id: 1, result: { instructions: "Token Matrix 多模态工具", serverInfo: { version: "0.7.0" } } },
    { id: 2, result: { tools: tools.map((name) => ({ name, inputSchema: { type: "object", properties: {}, required: [], additionalProperties: false } })) } },
    { id: 3, result: { isError: false, content: [{ text: JSON.stringify({ models: [{ model: "demo-image-pro" }] }) }] } },
    { id: 4, result: { isError: false, content: [{ text: JSON.stringify({ status: "succeeded", short_ref: "#M8A2F9", output_path: outputPath, markdown: "![demo](file:///tmp/TokenMatrix/media/2027-01-02/1000-demo-M8A2F9.png)" }) }] } },
  ].map((o) => JSON.stringify(o)).join("\n");

  assert.equal(
    v2McpFlowMatches(mkLines(
      ["media_catalog", "media_generate", "media_status"],
      "/tmp/TokenMatrix/media/2027-01-02/1000-demo-image-pro-M8A2F9.png",
    )),
    true,
  );
  assert.equal(
    v2McpFlowMatches(mkLines(
      ["media_catalog", "media_generate", "media_status", "media_cancel"],
      "/tmp/TokenMatrix/media/2027-01-02/1000-demo-image-pro-M8A2F9.png",
    )),
    false,
  );
  assert.equal(
    v2McpFlowMatches(mkLines(["media"], "/tmp/TokenMatrix/media/2027-01-02/a.png")),
    false,
  );
  assert.equal(
    v2McpFlowMatches(mkLines(
      ["media_catalog", "media_generate", "media_status"],
      "/tmp/wrong-dir/a.png",
    )),
    false,
  );

  const validNdjson = [
    JSON.stringify({ v: 1, ts: "2027-01-02T11:20:00.000Z", tool: "media_catalog", ok: true, stage: "completed" }),
    JSON.stringify({ v: 1, ts: "2027-01-02T11:20:01.000Z", tool: "media_generate", ok: true, stage: "completed", short_ref: "M8A2F9", download_host: "127.0.0.1:45678" }),
  ].join("\n");
  assert.equal(v2BlackboxMatches(validNdjson, "M8A2F9", "127.0.0.1:45678", ["lantern", "fixture-only"]), true);
  assert.equal(
    v2BlackboxMatches(
      validNdjson.replace("completed", "lantern"),
      "M8A2F9",
      "127.0.0.1:45678",
      ["lantern"],
    ),
    false,
  );
  assert.equal(
    v2BlackboxMatches(
      [
        JSON.stringify({ v: 1, ts: "2027-01-02T11:20:00.000Z", tool: "media_catalog", ok: true }),
        JSON.stringify({ v: 1, ts: "2027-01-02T11:20:01.000Z", tool: "media_generate", ok: true, short_ref: "M8A2F9", download_host: "127.0.0.1:45678", prompt: "must-forbid" }),
      ].join("\n"),
      "M8A2F9",
      "127.0.0.1:45678",
    ),
    false,
  );

  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    const missing = await runBlock("verifyAuto", { block: "media_v2_mcp_assert" }, ctx);
    assert.equal(missing.ok, false);
  } finally {
    await cleanup();
  }
});

test("write_file expandGatewayUrl 在云端 Mock 网关下展开为回环地址且真机默认回退主站", async () => {
  const { ctx, cleanup } = await makeIsolatedCtx();
  try {
    const defaultWrite = await runBlock(
      "setup",
      {
        block: "write_file",
        path: "~/.codex/config.toml",
        fixture: "codex-legacy-missing-imagegen.toml",
        expandGatewayUrl: true,
      },
      ctx
    );
    assert.equal(defaultWrite.ok, true, defaultWrite.detail);
    const defaultToml = await fs.readFile(path.join(ctx.homeDir, ".codex", "config.toml"), "utf8");
    assert.ok(
      defaultToml.includes('base_url = "https://token-matrix.com"'),
      `无 Mock 网关时应回退官方主站地址，实际:\n${defaultToml}`
    );

    let observedToml = "";
    let observedGateway = "";
    const report = await executeSingleCase(
      {
        schemaVersion: 1,
        id: "T-b22-expand-gateway",
        title: "cloud-auto Mock 网关先于 setup 展开夹具网关地址",
        scene: "B-老用户脏电脑",
        tier: "device-core",
        status: "active",
        platforms: ["windows", "macos", "linux"],
        cloudAuto: true,
        setup: [
          { block: "snapshot_home_paths", paths: ["~/.codex"] },
          {
            block: "write_file",
            path: "~/.codex/config.toml",
            fixture: "codex-legacy-missing-imagegen.toml",
            expandGatewayUrl: true,
          },
        ],
        action: { mode: "autorun", steps: ["mock action"] },
        verifyAuto: [],
        cleanup: [{ block: "restore_home_snapshot" }],
      },
      {
        cloudMode: true,
        contextOptions: {
          homeDir: ctx.homeDir,
          managedBinDir: ctx.managedBinDir,
          appLogFile: ctx.appLogFile,
          componentCacheDir: ctx.componentCacheDir,
          tmpDir: ctx.tmpDir,
        },
        actionRunner: async (_caseData, caseCtx) => {
          observedGateway = String(caseCtx.childEnv.TOKEN_MATRIX_GATEWAY_URL || "");
          observedToml = await fs.readFile(
            path.join(caseCtx.homeDir, ".codex", "config.toml"),
            "utf8"
          );
          return { ok: true, detail: "ok" };
        },
        logger: () => {},
      }
    );
    assert.equal(report.status, "PASS", JSON.stringify(report));
    assert.match(observedGateway, /^http:\/\/127\.0\.0\.1:\d+$/);
    assert.ok(
      observedToml.includes(`base_url = "${observedGateway}"`),
      `cloud-auto Mock 网关应早于 setup 写入夹具，期望 ${observedGateway}，实际:\n${observedToml}`
    );
  } finally {
    await cleanup();
  }
});
